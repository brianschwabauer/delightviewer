//! Edit mode (§4.5, §6 M4): the `Tab`-toggled markup/crop/grade layer.
//!
//! **What lives where.** `dlv-doc`'s [`EditDoc`] is what an edit *is* —
//! annotation ops in display-oriented source pixels, a crop, a grade — and
//! `dlv_doc::save` is how it becomes a file. This module is the *session*: the
//! tool in hand, the color and width on it, the drag in progress, the undo
//! stack, and the arithmetic that turns a point on screen into a point on the
//! picture and back.
//!
//! **The mapping is the whole trick.** M1's view transform draws the picture
//! as a quad whose rect is `fit_size(content) · scale` centered at
//! `viewport center + pan`. [`Mapping`] is that rect plus the region of the
//! picture it shows, so `to_image`/`to_screen` are two divisions — and because
//! the region is the *crop* when there is one, a cropped picture needs no
//! special case anywhere: the crop simply changes what "the content" is.
//!
//! Edit mode targets **stills**, since M5 **video and audio**, since M6
//! **animated stills**, and since M7 **PDFs** — where the marks are stored in
//! page points and belong to the page they were drawn on
//! ([`EditState::new_page`]), and where the one thing missing is the grade
//! (`Media::has_grade`). `Tab` on an SVG still says so and stays in view mode.
//! On a clip the grade
//! and the crop preview live through the frame shader and `i`/`o`/`;`/`'` cut
//! it down — see [`trim`] — and the full still tool set draws on it too, each
//! mark anchored at the playhead for as long as the editbar's slider says
//! ([`EditState::new_span`]). On an animated still **every** still tool is
//! available and the picture keeps moving: the ops are stored once, in source
//! pixels, and the bake puts them on every frame identically
//! (`dlv_doc::animsave`).

pub mod annotate;
pub mod crop;
pub mod grade;
pub mod straighten;
pub mod trim;

use std::path::{Path, PathBuf};

use dlv_doc::edit::{
    Annot, AnnotOp, EditDoc, History, Point, Rect, Span, StrokeSize, Style, Viewing,
    ANNOT_DURATION_DEFAULT_US, ANNOT_DURATION_MAX_US, ANNOT_DURATION_MIN_US, PALETTE,
};
use dlv_doc::Orientation;

use crate::gesture::{fit_size, Vec2, View};

/// The tools on the toolbar, in toolbar order (§5's `a b e p t x c`, plus the
/// highlighter and the hand).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Tool {
    /// No tool: drags pan the picture, exactly as they do in view mode. Not in
    /// §5 — see the progress log — but edit mode has to keep the gesture layer
    /// reachable, and every other tool wants the drag for itself.
    Pan,
    Arrow,
    Box,
    Ellipse,
    Highlight,
    Pen,
    Text,
    /// Place an adopted signature (§6 M9). Not a *shape* — the mark it makes is
    /// already decided, and the drag only says where and how big.
    Signature,
    Pixelate,
    Crop,
}

impl Tool {
    /// Every tool there is, in the order §5 lists them.
    ///
    /// No longer the *toolbar* — five of these share one slot now
    /// ([`Tool::SHAPES`], and see [`Media::toolbar`]) — so nothing in the app
    /// walks this list any more. It stays because it is the definition of
    /// "every tool", which is what the sweeps that check each one has an icon,
    /// a key and a cursor are written against.
    #[allow(dead_code)]
    pub const ALL: &'static [Tool] = &[
        Tool::Pan,
        Tool::Arrow,
        Tool::Box,
        Tool::Ellipse,
        Tool::Highlight,
        Tool::Pen,
        Tool::Text,
        Tool::Signature,
        Tool::Pixelate,
        Tool::Crop,
    ];

    /// The tools that share the toolbar's one **shape** slot, in the order its
    /// dropdown lists them.
    ///
    /// They are the tools you reach for occasionally and then not again for an
    /// hour: separate buttons spent a third of the strip on the tail of the
    /// distribution. Photoshop's answer, and this one: one slot, wearing
    /// whichever of them you used last.
    ///
    /// **The arrow leads, and is the default.** It is most of what anybody
    /// draws on a screenshot, so it is the shape the slot starts on and the
    /// first row of the list — the slot is only ever one click from the tool
    /// that does the quick annotation, and the rest are one click further.
    /// The **pixelate** joins the end of it for the opposite reason: a
    /// redaction is a rectangle dragged out of a corner exactly like a box is,
    /// and it was a permanent button for something most files never need.
    pub const SHAPES: &'static [Tool] = &[
        Tool::Arrow,
        Tool::Box,
        Tool::Ellipse,
        Tool::Highlight,
        Tool::Pen,
        Tool::Text,
        Tool::Pixelate,
    ];

    /// Does this tool live in the shape slot?
    pub fn is_shape(self) -> bool {
        Tool::SHAPES.contains(&self)
    }

    pub fn label(self) -> &'static str {
        match self {
            Tool::Pan => "pan",
            Tool::Arrow => "arrow",
            Tool::Box => "box",
            Tool::Ellipse => "ellipse",
            Tool::Highlight => "highlight",
            Tool::Pen => "pen",
            Tool::Text => "text",
            Tool::Signature => "signature",
            Tool::Pixelate => "pixelate",
            Tool::Crop => "crop",
        }
    }

    /// The key that selects it, for the toolbar's caption.
    pub fn key(self) -> &'static str {
        match self {
            Tool::Pan => "v",
            Tool::Arrow => "a",
            Tool::Box => "b",
            Tool::Ellipse => "e",
            Tool::Highlight => "h",
            Tool::Pen => "p",
            Tool::Text => "t",
            Tool::Signature => "n",
            Tool::Pixelate => "x",
            Tool::Crop => "c",
        }
    }

    /// Does a drag with this tool belong to the edit layer rather than to the
    /// gesture machine?
    pub fn claims_drag(self) -> bool {
        self != Tool::Pan
    }

    /// What the pointer looks like with this tool in hand (`delightful-ui` §2:
    /// a wrong or missing cursor reads as broken). The crop's own handles say
    /// more than this does and override it (`crop::Handle::cursor`).
    pub fn cursor(self) -> egui::CursorIcon {
        match self {
            // Not a tool: the picture is the thing being handled.
            Tool::Pan => egui::CursorIcon::Grab,
            // Everything drawn by dragging a rectangle out of a corner, which
            // is what a crosshair means everywhere else.
            Tool::Arrow | Tool::Box | Tool::Ellipse | Tool::Highlight | Tool::Pen => {
                egui::CursorIcon::Crosshair
            }
            // A caret, because a click here starts typing.
            Tool::Text => egui::CursorIcon::Text,
            // The spreadsheet cell cursor: a crosshair that says "a region of
            // this grid", which is exactly what a mosaic is.
            Tool::Pixelate => egui::CursorIcon::Cell,
            // The same crosshair the drawn shapes wear: a signature is dragged
            // out of a corner like a box, and only its aspect is fixed.
            Tool::Signature => egui::CursorIcon::Crosshair,
            Tool::Crop => egui::CursorIcon::Crosshair,
        }
    }
}

/// What edit mode is open on — which decides which tools exist (§6 M5).
///
/// A clip gets the crop, the grade, the trim keys **and**, since the video
/// annotations, the whole still tool set. M5 refused them on a model question
/// rather than a technical one — "does the arrow stay for the whole clip? does
/// it follow the subject?" — and the answer is neither: an annotation on a
/// clip is a static overlay anchored at the playhead, lasting [`TimeSpan`]'s
/// worth of seconds and then gone. An audio file has no picture at all, so it
/// gets the trim keys and nothing else.
///
/// [`TimeSpan`]: dlv_doc::edit::Span
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Media {
    Still,
    /// gif / apng / animated webp / avif sequence (§6 M6). Every still tool,
    /// applied to every frame — an annotation on a picture that moves is a
    /// static overlay, which is the only reading that does not invent a
    /// question about time. What it does *not* get is a trim: that is video's
    /// domain, and an animated still has no transport to trim against.
    Animated,
    Video,
    Audio,
    /// A PDF (§6 M7). Every annotation tool and the crop, drawn in **page
    /// points** on whichever page is on screen — and no grade: a document's
    /// colors are its author's, the ink is the ink, and an exposure slider
    /// over a page of text is a control with nothing to say. No trim either;
    /// a page has no clock, it has neighbors.
    Document,
    /// A 3D model (§6 M11). Every annotation tool and the signature, in
    /// **screen space over a frozen camera** — `Tab` stops the orbit, because
    /// what you are marking up is a *shot*, the way a clip's mark is anchored
    /// at a moment rather than to the subject.
    ///
    /// No grade, for the document's reason: the colors on screen are the
    /// shader's, not the file's, and lifting the shadows of a matcap is
    /// grading the renderer rather than the model. **And no crop**, which is
    /// the one genuinely new answer here — a crop of a shot you compose with
    /// the camera *is* the camera, so the tool would be a second, worse
    /// spelling of the dolly that is already under your hand.
    Model,
    /// An SVG (§6 M12). The document's tool set **minus the pixelate**, drawn
    /// in the drawing's own `viewBox` coordinates and saved as native elements
    /// spliced into the file's own text (`dlv_doc::svgsave`).
    ///
    /// No grade, for the document's reason — the colors are the author's, and
    /// they are in the source, where a slider has no business. And **no
    /// pixelate**, which is this milestone's own answer: a mosaic drawn over an
    /// SVG would leave the words it covered sitting in the markup underneath
    /// it, and a redaction that can be read with a text editor is not a
    /// redaction. Rasterizing the document to make it true would turn a drawing
    /// into a picture, which is not a thing a drawing editor may do behind your
    /// back — so the tool is absent, and `x` says why.
    Drawing,
}

impl Media {
    /// Can this document be drawn on with `tool` at all? A key that names a
    /// tool this document does not have means nothing here — it is not a
    /// mis-press to complain about. Only a sound file has none of them: since
    /// the video annotations, everything with a picture takes every tool.
    pub fn allows(self, tool: Tool) -> bool {
        if tool == Tool::Crop {
            return self.has_crop();
        }
        if tool == Tool::Pixelate {
            return self.has_pixelate();
        }
        if tool == Tool::Signature {
            return self.has_signature();
        }
        self != Media::Audio
    }

    /// Is there anything here worth signing? **A page, and only a page.**
    ///
    /// Signing is a thing you do to a *document* — a lease, a form, a letter —
    /// and the tool carried the same permanent button on a screenshot, a clip
    /// and a 3D model, where nobody has ever wanted to put their name. It is
    /// not a shape either (the mark it makes is already decided), so it keeps
    /// its own slot rather than joining [`Tool::SHAPES`] — it simply is not on
    /// the strip at all anywhere else, the way the crop is not on a model.
    pub fn has_signature(self) -> bool {
        matches!(self, Media::Document)
    }

    /// Is there a redaction to offer? Everything with pixels of its own can be
    /// mosaicked truthfully; a **drawing** cannot, and [`Media::Drawing`] says
    /// why.
    pub fn has_pixelate(self) -> bool {
        !matches!(self, Media::Audio | Media::Drawing)
    }

    /// Is there a crop to offer? Everything with pixels of its own has one; a
    /// model does not, and [`Media::Model`] says why.
    pub fn has_crop(self) -> bool {
        !matches!(self, Media::Audio | Media::Model)
    }

    /// Is there a **rotation and a flip** to offer (§6 M15) — the rows behind
    /// the crop slot's caret, and so whether it wears one at all?
    ///
    /// **A picture in a raster, and only that.** A still, an animated still and
    /// a clip are pixels in a rectangle, and turning that rectangle is the
    /// oldest thing anybody does to a photograph held the wrong way up. The
    /// other four are each a *no* with its own reason:
    ///
    /// - A **page** and a **drawing** have a rotation already, and it belongs to
    ///   the document: a PDF says which way up it is (`/Rotate`), an SVG has a
    ///   `viewBox` and a transform, and turning either one is editing the
    ///   document's own geometry rather than putting an edit on top of it. The
    ///   viewer would have to write that rotation into the file, which is a
    ///   different feature in a different milestone.
    /// - A **model** is not held the wrong way up, it is *orbited* — the camera
    ///   is the rotation, and a second one over the top of it would be a
    ///   picture turned sideways inside a window you can already turn.
    /// - A **sound file** has no rectangle.
    pub fn has_orient(self) -> bool {
        matches!(self, Media::Still | Media::Animated | Media::Video)
    }

    /// Is there a **free-angle straighten** to offer — the ruler and the level
    /// under the crop frame?
    ///
    /// **A still, and only a still.** The turn is a resample: every pixel of
    /// the output is read back through it from the ones around it, which a
    /// still does once on its way to a file. An animation would do it for
    /// every frame of every loop and a clip for every frame of the walk, and
    /// neither path has the resampler — so neither is offered one, rather
    /// than offered one that the preview shows and the save does not keep. A
    /// page, a drawing and a model have [`Media::has_orient`]'s reasons.
    pub fn has_straighten(self) -> bool {
        matches!(self, Media::Still)
    }

    /// The toolbar's slots, in order, with the shape slot standing in for
    /// whichever of [`Tool::SHAPES`] is in hand.
    ///
    /// Four at most now: the hand, the shape, the signature where there is
    /// something to sign, and the crop. The arrow and the pixelate moved into
    /// the shape list, which is where every tool that draws by dragging a
    /// rectangle out of a corner belongs.
    pub fn toolbar(self, shape: Tool) -> Vec<Tool> {
        match self {
            Media::Still
            | Media::Animated
            | Media::Video
            | Media::Document
            | Media::Model
            | Media::Drawing => {
                let mut tools = vec![Tool::Pan, self.shape_or_first(shape)];
                if self.has_signature() {
                    tools.push(Tool::Signature);
                }
                if self.has_crop() {
                    tools.push(Tool::Crop);
                }
                tools
            }
            Media::Audio => Vec::new(),
        }
    }

    /// Which slot of [`Media::toolbar`] is the shape slot, if any.
    pub fn shape_slot(self) -> Option<usize> {
        match self {
            Media::Still
            | Media::Animated
            | Media::Video
            | Media::Document
            | Media::Model
            | Media::Drawing => Some(1),
            Media::Audio => None,
        }
    }

    /// The shape list, for this kind of document — [`Tool::SHAPES`] minus the
    /// ones it does not have. A drawing has no pixelate, and offering one on a
    /// list it cannot act on would be a row that answers with a toast.
    pub fn shapes(self) -> Vec<Tool> {
        Tool::SHAPES
            .iter()
            .copied()
            .filter(|t| self.allows(*t))
            .collect()
    }

    /// `shape` if this document has it, and the first shape it does have
    /// otherwise — so a pixelate remembered from a screenshot does not sit in
    /// an SVG's shape slot doing nothing.
    fn shape_or_first(self, shape: Tool) -> Tool {
        match self.allows(shape) && shape.is_shape() {
            true => shape,
            false => self.shapes().first().copied().unwrap_or(Tool::Arrow),
        }
    }

    /// Does the palette and the stroke width mean anything here?
    pub fn has_annotations(self) -> bool {
        !matches!(self, Media::Audio)
    }

    /// Is there a color grade to offer?
    ///
    /// A sound file has no picture to grade and a **document** has a picture
    /// nobody wants graded: a PDF is ink on paper, and lifting its shadows is
    /// not a thing anybody has ever wanted to do to a contract. The toolbar
    /// simply does not carry the button, the same way audio's does not — an
    /// absent control is a clearer statement than a disabled one — and `g`
    /// says so out loud, because a key that silently does nothing reads as
    /// broken.
    pub fn has_grade(self) -> bool {
        !matches!(
            self,
            Media::Audio | Media::Document | Media::Model | Media::Drawing
        )
    }

    /// Does an annotation drawn here get a time window — and therefore does the
    /// editbar carry the slider that sets how long one lasts?
    pub fn is_timed(self) -> bool {
        matches!(self, Media::Video)
    }

    /// Does an annotation drawn here belong to one **page** rather than to the
    /// whole document? The paged counterpart of [`Media::is_timed`], and the
    /// only two axes there are.
    pub fn is_paged(self) -> bool {
        matches!(self, Media::Document)
    }

    pub fn from_kind(kind: dlv_doc::DocKind) -> Media {
        match kind {
            dlv_doc::DocKind::AnimatedStill => Media::Animated,
            dlv_doc::DocKind::Video => Media::Video,
            dlv_doc::DocKind::Audio => Media::Audio,
            dlv_doc::DocKind::Pdf => Media::Document,
            dlv_doc::DocKind::Model => Media::Model,
            dlv_doc::DocKind::Svg => Media::Drawing,
            _ => Media::Still,
        }
    }
}

/// A live text field, anchored where it was clicked.
pub struct TextEntry {
    /// Where the text starts, in display-oriented source pixels.
    pub at: Point,
    pub text: String,
    pub size: f32,
    pub color: dlv_doc::edit::Color,
    /// Take focus on the first frame, like the rename field does.
    pub fresh: bool,
    /// The annotation this field is *re*-typing, if it was opened by
    /// double-clicking one with the hand. The op stays in the list while it is
    /// open — `annotate::draw` skips it — so `Esc` leaves it exactly as it was
    /// and committing writes over it in place, keeping its position in the
    /// stacking order.
    pub editing: Option<usize>,
}

/// A selection rectangle being dragged out with the hand, in source pixels.
///
/// **Why the hand's empty space and not a tenth tool.** With the swipe gone
/// from edit mode (`Gestures::set_swipe_navigates`) a drag on a fitted picture
/// with the hand in hand did *nothing at all* — the picture already fits, so
/// there is no pan, and there is no longer a file to hand off to. That empty
/// gesture is the one every editor spends on a marquee, and it is the gesture
/// anybody would try first.
///
/// It stands down the moment the drag would mean something else: with the
/// picture zoomed in a drag is a pan, and with any tool but the hand a drag is
/// the mark that tool makes.
pub struct Marquee {
    /// Where the drag started, and where it is now.
    pub start: Point,
    pub current: Point,
    /// What was selected before it began. Empty unless Shift was held at the
    /// press, which is what makes the rectangle *add* rather than replace.
    pub base: Vec<usize>,
}

impl Marquee {
    pub fn rect(&self) -> Rect {
        Rect::from_corners(self.start, self.current)
    }
}

/// The whole edit session for one file.
pub struct EditState {
    /// The file these edits belong to. Edits do not follow the viewer to the
    /// next picture.
    pub path: PathBuf,
    /// Which kind of document this is an edit of — the toolbar and the keys
    /// that do anything both follow from it.
    pub media: Media,
    pub doc: EditDoc,
    pub history: History,
    pub tool: Tool,
    /// The last shape used, which is what the toolbar's one shape slot wears
    /// and what clicking it picks up. Defaults to the **arrow** — the tool a
    /// quick annotation is made of, and the one the slot should be sitting on
    /// when the strip appears.
    pub shape: Tool,
    /// Is the shape slot's dropdown showing? Opened by the caret, or by
    /// pressing and holding the slot itself.
    pub shape_menu_open: bool,
    /// Is the **crop** slot's dropdown showing — the crop, the four rotations
    /// and the two flips (§6 M15)? Opened the same two ways, and only on a
    /// document that has a rotation to offer ([`Media::has_orient`]).
    pub crop_menu_open: bool,
    /// The signatures that have been adopted (§6 M9), oldest first — a copy of
    /// the app's own list, taken when the session opened and appended to when
    /// one is adopted while it is open.
    ///
    /// **On the session, not looked up on demand.** A placed signature carries
    /// its own ink (`AnnotOp::Signature`), so this list is only ever the
    /// *menu*: what the toolbar offers, and what the tool arms itself with.
    pub signatures: Vec<dlv_doc::Signature>,
    /// Which of them the tool would place — an index into `signatures`. `None`
    /// when none has been adopted, which is what a first run looks like and
    /// what makes reaching for the tool open the modal instead.
    pub signature: Option<usize>,
    /// Is the signature slot's dropdown showing? Same grammar as the shape
    /// slot's, because it is the same control.
    pub signature_menu_open: bool,
    /// Is the save button's dropdown showing?
    pub save_menu_open: bool,
    /// Index into [`PALETTE`].
    pub color: usize,
    /// Has anybody actually *chosen* a color, or is this still the default?
    ///
    /// One thing rests on it: **a signature is ink**, and reaching for the
    /// signature tool with the palette untouched moves it to black, because a
    /// red signature is not a signature. Once a color has been picked on
    /// purpose the app never moves it again — a control that overrides a
    /// deliberate choice is worse than one that starts on the wrong value.
    pub color_chosen: bool,
    /// Is the **stroke** dropdown showing — the color, the width, and (on a
    /// clip) how long a mark lasts, in one plate?
    ///
    /// The toolbar wears one button, drawn as a sample of the stroke it would
    /// make, because in practice one color and one width do almost every job.
    /// The nine colors, the three widths and the duration were three controls
    /// spread across a third of the strip to say what a single line of ink
    /// says at a glance; they are one click, or a number key, away.
    pub stroke_menu_open: bool,
    /// How thick the stroke is, as a preset. The width in source pixels falls
    /// out of it and the frame's size ([`EditState::stroke_width`]).
    pub size: StrokeSize,
    /// The grade panel (`g`), and which of its rows the arrow keys move.
    pub grade_open: bool,
    pub grade_row: usize,
    /// An annotation being dragged out.
    pub drag: Option<annotate::Drag>,
    /// The annotations the hand has hold of, as indices into `doc.annots`.
    ///
    /// Annotations are **non-destructive**: every one of them can be picked up
    /// again with `v`, moved, deleted, and — for text — retyped. Kept as
    /// indices rather than ids because the list is short, is only ever
    /// appended to and removed from in one place, and every operation that
    /// reorders it (undo, redo, reset) puts the selection down.
    ///
    /// **A list, not one.** A marquee ([`Marquee`]) can pick up several at
    /// once, and several at once is exactly what "move that group down a bit"
    /// and "get rid of all of those" want. One selected annotation is still
    /// the case that wears handles: a corner and a knob describe *a* shape,
    /// and what a rotate knob on a set of six would even mean is a question
    /// with no answer anyone would guess. So a set moves and deletes, and
    /// resizing and turning stay the single selection's.
    pub selected: Vec<usize>,
    /// The selection rectangle being dragged out, if any.
    pub marquee: Option<Marquee>,
    /// The gesture in progress on the selection — a move, a corner, the
    /// rotate knob, or one end of an arrow.
    pub grab: Option<annotate::Grab>,
    /// The crop tool's live rectangle and handle drag (`c`).
    pub crop: Option<crop::CropState>,
    pub text: Option<TextEntry>,
    /// The first `X` press, waiting for the second that commits the cut
    /// (§6 M5). Not part of the document: it is a half-typed gesture, and it
    /// must not land on the undo stack.
    pub pending_cut: Option<i64>,
    /// Where the playhead is and where the clip ends, restated every frame from
    /// the transport ([`EditState::set_clock`]). `None` for everything with no
    /// time axis, which is what makes a still's annotations timeless.
    pub clock: Option<Clock>,
    /// Which page is on screen, restated every frame from the vector view
    /// ([`EditState::set_page`]) exactly as `clock` is from the transport.
    /// `None` for everything that is not paged, which is what makes every
    /// other document's annotations belong to the whole of it.
    ///
    /// A page turn in edit mode is allowed and means only one thing: which
    /// marks are visible and hittable. Nothing is carried across — an arrow
    /// drawn on page 3 is a fact about page 3.
    pub page: Option<usize>,
    /// How long a **new** annotation lasts, in microseconds — the editbar's
    /// scrubbable number. Only new ones: once an annotation exists its window
    /// is a fact about the document, and changing this must not reach back and
    /// alter six marks you already placed.
    pub annot_duration_us: i64,
    /// The number being *typed* into that control, when it has been clicked
    /// rather than dragged. Live text, so it holds whatever is half-entered —
    /// [`dlv_doc::edit`]'s value only moves when it commits.
    pub duration_field: Option<DurationField>,
    /// True once the current document has been written to a file, so leaving
    /// does not nag about edits that are already on disk.
    pub saved: bool,
    /// A save over the file landed after this session was edited further,
    /// so the session still holds, in its document or its undo history, what
    /// that save baked into the file. The store does not get it (it would go
    /// on the new bytes twice) and leaving asks. Cleared only by a save over
    /// the file that lands with nothing done since; the session ending ends
    /// it too.
    pub baked: bool,
}

/// The duration control, being typed into.
pub struct DurationField {
    pub text: String,
    /// Take focus on the first frame, as the rename and annotation fields do.
    pub fresh: bool,
}

/// The transport, as the edit layer needs it: where the playhead is, and where
/// the clip ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Clock {
    pub now_us: i64,
    pub end_us: i64,
}

impl EditState {
    pub fn new(path: &Path, media: Media) -> EditState {
        EditState {
            path: path.to_path_buf(),
            media,
            doc: EditDoc::default(),
            history: History::new(),
            // Arrow is the tool a screenshot annotator reaches for first, and
            // it is satty's default too — on a clip as much as on a still,
            // since a clip has an arrow now. A sound file has no tools, so it
            // lands on the hand.
            tool: match media {
                Media::Audio => Tool::Pan,
                _ => Tool::Arrow,
            },
            shape: media.shape_or_first(Tool::Arrow),
            shape_menu_open: false,
            crop_menu_open: false,
            signatures: Vec::new(),
            signature: None,
            signature_menu_open: false,
            save_menu_open: false,
            color: 0,
            color_chosen: false,
            stroke_menu_open: false,
            size: StrokeSize::default(),
            grade_open: false,
            grade_row: 0,
            drag: None,
            selected: Vec::new(),
            marquee: None,
            grab: None,
            crop: None,
            text: None,
            pending_cut: None,
            clock: None,
            page: None,
            annot_duration_us: ANNOT_DURATION_DEFAULT_US,
            duration_field: None,
            saved: true,
            baked: false,
        }
    }

    /// Restate the transport. Called once a frame while edit mode — or preview
    /// mode's overlay — is open on a clip, so no path into the mode can forget
    /// to say what time it is.
    pub fn set_clock(&mut self, clock: Option<Clock>) {
        self.clock = clock;
    }

    /// Restate which page is showing. Called once a frame while a document is
    /// open, for the reason [`EditState::set_clock`] is: no path into or out of
    /// the mode, and no page turn, can leave the overlay drawing the page of a
    /// moment ago.
    pub fn set_page(&mut self, page: Option<usize>) {
        self.page = page;
    }

    /// The playhead, for everything that asks "is this one on screen".
    pub fn now_us(&self) -> Option<i64> {
        self.clock.map(|c| c.now_us)
    }

    /// Where and when the document is being looked at — the one question
    /// `draw`, `hit_test` and the marquee ask, so a mark on another page and a
    /// mark whose moment has passed are hidden by the same rule.
    pub fn viewing(&self) -> Viewing {
        Viewing {
            now_us: self.now_us(),
            page: self.page,
        }
    }

    /// The page a mark committed **right now** belongs to — `None` on
    /// everything unpaged, which is the identity every still relies on.
    pub fn new_page(&self) -> Option<usize> {
        self.page.filter(|_| self.media.is_paged())
    }

    /// The window an annotation committed **right now** would get. `None` on a
    /// document with no clock, which is every still.
    pub fn new_span(&self) -> Option<Span> {
        self.clock
            .map(|c| Span::at(c.now_us, self.annot_duration_us, c.end_us))
    }

    /// Drop anything from the selection that is no longer on screen — the
    /// playhead has run past it, or the page it lives on has been turned. The
    /// handles of a mark nobody can see are handles on nothing.
    pub fn prune_selection(&mut self) {
        let viewing = self.viewing();
        let annots = &self.doc.annots;
        self.selected
            .retain(|i| annots.get(*i).is_some_and(|a| a.shows(viewing)));
        if self.selected.is_empty() {
            self.grab = None;
        }
    }

    /// How long the next annotation lasts, held to the range the control
    /// offers — what a scrub and a typed number both land on.
    pub fn set_annot_duration(&mut self, us: i64) {
        self.annot_duration_us = us.clamp(ANNOT_DURATION_MIN_US, ANNOT_DURATION_MAX_US);
    }

    /// Is a field on this session taking the keyboard?
    ///
    /// While one is, the keymap stands down entirely (`App::route_keys`): `q`
    /// has to type a `q` into a note, and — the reason this now covers two
    /// fields rather than one — `1`–`9` is the color palette, so typing "12"
    /// into a field of digits would otherwise repaint the strip twice on its
    /// way to a number.
    pub fn claims_keyboard(&self) -> bool {
        self.text.is_some() || self.duration_field.is_some()
    }

    /// Click the number: open it for typing, primed with what it says now, so
    /// the first keystroke can replace the whole of it.
    pub fn open_duration_field(&mut self) {
        self.duration_field = Some(DurationField {
            text: (self.annot_duration_us / 1_000_000).to_string(),
            fresh: true,
        });
    }

    /// Close the field, taking what was typed if it parses. Garbage puts the
    /// old number back — the one thing a field of digits must never do is
    /// silently mean a number nobody typed.
    ///
    /// `keep` is false for Esc, which discards whatever is in it.
    pub fn close_duration_field(&mut self, keep: bool) -> bool {
        let Some(field) = self.duration_field.take() else {
            return false;
        };
        if keep {
            if let Some(us) = crate::ui::editbar::parse_duration(&field.text) {
                self.set_annot_duration(us);
            }
        }
        true
    }

    /// The stroke width, in source pixels, for a picture of this size — see
    /// [`StrokeSize`]. Every op is stored with the width it resolved to, so a
    /// picture is never re-measured after the fact.
    pub fn stroke_width(&self, bounds: Rect) -> f32 {
        self.size.width_for(bounds.width(), bounds.height())
    }

    pub fn style(&self, bounds: Rect) -> Style {
        Style {
            color: PALETTE[self.color.min(PALETTE.len() - 1)].1,
            width: self.stroke_width(bounds),
        }
    }

    pub fn color(&self) -> dlv_doc::edit::Color {
        PALETTE[self.color.min(PALETTE.len() - 1)].1
    }

    /// Record the document before a change, then hand it over to be mutated.
    pub fn checkpoint(&mut self) {
        self.history.checkpoint(&self.doc);
        self.saved = false;
    }

    /// Land a finished annotation, with the window the clock says it gets.
    ///
    /// **The window is taken here, at the commit**, not at the press that
    /// started the drag: a shape's anchor is the moment it became a shape, and
    /// for the one op that is typed rather than dragged — text — the commit is
    /// the only moment there is. One rule for all seven.
    pub fn push(&mut self, op: AnnotOp) {
        if op.is_degenerate() {
            return;
        }
        let shown = self.new_span();
        let page = self.new_page();
        self.checkpoint();
        self.doc.annots.push(Annot { op, shown, page });
    }

    pub fn undo(&mut self) -> bool {
        match self.history.undo(&self.doc) {
            Some(doc) => {
                self.doc = doc;
                self.clear_selection();
                self.saved = false;
                true
            }
            None => false,
        }
    }

    pub fn redo(&mut self) -> bool {
        match self.history.redo(&self.doc) {
            Some(doc) => {
                self.doc = doc;
                self.clear_selection();
                self.saved = false;
                true
            }
            None => false,
        }
    }

    /// Put the selection down. Called by everything that replaces the
    /// annotation list wholesale — an index into a list that is no longer the
    /// same list points at the wrong annotation, which is worse than pointing
    /// at none.
    pub fn clear_selection(&mut self) {
        self.selected.clear();
        self.marquee = None;
        self.grab = None;
    }

    /// The one selected annotation, when there is exactly one — the case that
    /// wears handles and can be resized, turned and retyped.
    pub fn only_selected(&self) -> Option<usize> {
        match self.selected.as_slice() {
            [i] => Some(*i),
            _ => None,
        }
    }

    pub fn is_selected(&self, index: usize) -> bool {
        self.selected.contains(&index)
    }

    /// Select exactly one, replacing whatever was selected.
    pub fn select_only(&mut self, index: usize) {
        self.selected.clear();
        self.selected.push(index);
    }

    /// `Delete` — remove every selected annotation, in **one** undo step.
    /// False when there was nothing selected, so the key can mean something
    /// else.
    pub fn delete_selected(&mut self) -> bool {
        // Descending, so each removal cannot shift an index still to come.
        let mut doomed: Vec<usize> = self
            .selected
            .iter()
            .copied()
            .filter(|i| *i < self.doc.annots.len())
            .collect();
        doomed.sort_unstable();
        doomed.dedup();
        if doomed.is_empty() {
            self.clear_selection();
            return false;
        }
        self.checkpoint();
        for i in doomed.into_iter().rev() {
            self.doc.annots.remove(i);
        }
        self.clear_selection();
        true
    }

    /// Are there edits on screen that are not on disk?
    pub fn is_dirty(&self) -> bool {
        !self.saved && !self.doc.is_clean()
    }

    /// Shut every dropdown on the strip. They are mutually exclusive — two
    /// open menus over one small window is two menus you have to dismiss.
    ///
    /// The duration field lives **inside** the stroke dropdown, so closing
    /// that plate has to land what is half-typed in it rather than let the
    /// number vanish with the menu it was standing in.
    pub fn close_menus(&mut self) {
        self.stroke_menu_open = false;
        self.close_duration_field(true);
        self.close_other_menus();
    }

    /// Every dropdown *but* the stroke one — what opening the duration field
    /// needs, since that field is a row of the stroke plate and closing it
    /// would be closing the thing being clicked.
    pub fn close_other_menus(&mut self) {
        self.shape_menu_open = false;
        self.crop_menu_open = false;
        self.signature_menu_open = false;
        self.save_menu_open = false;
    }

    /// Pick a color, and remember that it was picked.
    pub fn set_color(&mut self, index: usize) {
        self.color = index.min(PALETTE.len() - 1);
        self.color_chosen = true;
    }

    /// The signature the tool would place, if there is one.
    pub fn chosen_signature(&self) -> Option<&dlv_doc::Signature> {
        self.signatures.get(self.signature?)
    }

    /// Hand the session the app's list, keeping the selection on the **last**
    /// one — the most recent adoption, which is the one somebody just made and
    /// the one they are most likely to want again.
    pub fn set_signatures(&mut self, signatures: Vec<dlv_doc::Signature>) {
        self.signature = signatures.len().checked_sub(1);
        self.signatures = signatures;
    }

    /// `+`/`-` — one step along small → medium → large.
    pub fn set_size(&mut self, delta: i32) {
        self.size = self.size.step(delta);
    }

    /// Cancel whatever is in progress, innermost first (§5's layered Esc).
    /// Returns false when there was nothing to cancel and Esc should fall
    /// through to leaving edit mode.
    pub fn cancel(&mut self) -> bool {
        // The duration field is the innermost thing on the strip — it is a row
        // *inside* the stroke dropdown, so it has to go before the plate it is
        // standing on — and, unlike the text annotation below it, Esc
        // **discards** what is in it. Half a number is not worth keeping, and
        // there is nothing to lose: the old duration is still there.
        if self.close_duration_field(false) {
            return true;
        }
        if self.stroke_menu_open
            || self.shape_menu_open
            || self.crop_menu_open
            || self.signature_menu_open
            || self.save_menu_open
        {
            self.close_menus();
            return true;
        }
        // The crop band's ratio menu (and its field, should a script reach
        // here past the field's own keyboard) is a dropdown like those.
        if self
            .crop
            .as_mut()
            .is_some_and(crop::CropState::close_aspect_ui)
        {
            return true;
        }
        // **Text is always committed.** Esc leaves the field, it does not
        // throw away what was typed in it: the keystroke people reach for to
        // *stop typing* must not be the one that loses the sentence. Nothing
        // is lost either way — `u` undoes the note, which is the key that
        // means "take that back".
        if self.text.is_some() {
            annotate::commit_text(self);
            return true;
        }
        // A half-typed `X` is the innermost thing of all: it is one keystroke
        // from removing a range, and Esc has to be able to take it back.
        if self.pending_cut.take().is_some() {
            return true;
        }
        if self.drag.take().is_some() {
            return true;
        }
        // A half-dragged selection rectangle is inside the selection it would
        // have made, so it goes first.
        if self.marquee.take().is_some() {
            return true;
        }
        // The armed level is inside the crop it would turn: Esc puts it down
        // — a line half drawn with it — and leaves the crop in hand.
        if let Some(crop) = &mut self.crop {
            if crop.level.take().is_some() {
                return true;
            }
        }
        // A selection is a visible state, so Esc has to be able to put it down
        // before it starts closing the mode around it.
        if !self.selected.is_empty() {
            self.selected.clear();
            self.grab = None;
            return true;
        }
        if self.crop.take().is_some() {
            return true;
        }
        if self.grade_open {
            self.grade_open = false;
            return true;
        }
        false
    }
}

// ── Screen ↔ picture ───────────────────────────────────────────────────────

/// Where the picture is on screen, and which part of it that rectangle shows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    /// The quad, in screen points.
    pub screen: egui::Rect,
    /// The region of the picture inside it, in display-oriented source pixels.
    pub content: Rect,
}

impl Mapping {
    /// The rect `draw_item` would place for `content` inside `area` under
    /// `view` — the same arithmetic, and the reason annotations land exactly
    /// where they are drawn at any zoom.
    pub fn new(area: egui::Rect, content: Rect, view: View, offset: egui::Vec2) -> Mapping {
        let size = Vec2::new(content.width().max(1.0), content.height().max(1.0));
        let fitted = fit_size(size, Vec2::new(area.width(), area.height()));
        let placed = egui::Rect::from_center_size(
            area.center() + egui::vec2(view.pan.x, view.pan.y) + offset,
            egui::vec2(fitted.x * view.scale, fitted.y * view.scale),
        );
        Mapping {
            screen: placed,
            content,
        }
    }

    /// Screen points per source pixel.
    pub fn scale(&self) -> f32 {
        self.screen.width() / self.content.width().max(1.0)
    }

    pub fn to_screen(self, p: Point) -> egui::Pos2 {
        let k = self.scale();
        egui::pos2(
            self.screen.left() + (p.x - self.content.x0) * k,
            self.screen.top() + (p.y - self.content.y0) * k,
        )
    }

    pub fn to_image(self, p: egui::Pos2) -> Point {
        let k = self.scale().max(1e-6);
        Point::new(
            self.content.x0 + (p.x - self.screen.left()) / k,
            self.content.y0 + (p.y - self.screen.top()) / k,
        )
    }

    pub fn rect_to_screen(&self, r: Rect) -> egui::Rect {
        egui::Rect::from_two_pos(
            self.to_screen(Point::new(r.x0, r.y0)),
            self.to_screen(Point::new(r.x1, r.y1)),
        )
    }
}

/// The pointer, as the edit layer wants it: absolute screen points, and the
/// three edges of a drag. Built from egui's input, or synthesized by the
/// `DLV_DEBUG_CMDS` `drag=` step (§8) — which is the whole reason it is a
/// struct rather than four arguments.
#[derive(Debug, Clone, Copy, Default)]
pub struct Pointer {
    pub pos: Option<egui::Pos2>,
    pub down: bool,
    pub pressed: bool,
    pub released: bool,
    /// The second click of a double, as egui counts them. Only the chrome
    /// reads it — a double-click on a *slider* is "put it back", which is the
    /// idiom every mixer and every color panel already has.
    pub double: bool,
    /// Is Shift down? The one modifier the picture layer reads: it keeps a
    /// resize's proportions and snaps a rotation to 15°.
    pub shift: bool,
}

// ── The UV permutation, generalized ────────────────────────────────────────

/// The source UV a **display** UV samples, under an EXIF orientation.
///
/// `app.rs::push_oriented_quad` has this as a table of four corners, which is
/// all an uncropped picture needs. A *crop* is an arbitrary sub-rectangle of
/// display space, so its corners have to be mapped one at a time — this is
/// that map, and a unit test asserts it reproduces the table exactly at the
/// four corners for all eight orientations.
/// It lives on [`Orientation`] itself now (`dlv_doc::Orientation::source_uv`),
/// because the *composition* of two orientations is defined in terms of it —
/// see `Orientation::then`, which is what a user rotation on top of an EXIF tag
/// goes through. This is the name the app calls it by, kept because it is the
/// one that says which direction the map runs.
pub fn display_uv_to_source(u: f32, v: f32, orientation: Orientation) -> (f32, f32) {
    orientation.source_uv(u, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> egui::Rect {
        egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(800.0, 600.0))
    }

    #[test]
    fn a_point_survives_a_round_trip_at_any_zoom() {
        for scale in [0.5f32, 1.0, 2.7, 6.0] {
            let view = View {
                scale,
                pan: Vec2::new(37.0, -12.0),
            };
            let m = Mapping::new(
                area(),
                Rect::from_size(1200.0, 900.0),
                view,
                egui::Vec2::ZERO,
            );
            for p in [
                Point::new(0.0, 0.0),
                Point::new(1200.0, 900.0),
                Point::new(613.0, 240.5),
            ] {
                let back = m.to_image(m.to_screen(p));
                assert!((back.x - p.x).abs() < 0.01, "{scale}: {back:?} vs {p:?}");
                assert!((back.y - p.y).abs() < 0.01, "{scale}: {back:?} vs {p:?}");
            }
        }
    }

    /// At fit, a landscape picture in a landscape window is letterboxed
    /// top/bottom, and its corners land on the letterbox edges.
    #[test]
    fn fit_places_the_picture_where_draw_item_does() {
        let m = Mapping::new(
            area(),
            Rect::from_size(1600.0, 800.0),
            View::FIT,
            egui::Vec2::ZERO,
        );
        assert!((m.screen.width() - 800.0).abs() < 0.01);
        assert!((m.screen.height() - 400.0).abs() < 0.01);
        assert!((m.screen.top() - 100.0).abs() < 0.01);
        assert!((m.scale() - 0.5).abs() < 1e-4);
    }

    /// A crop changes what "the content" is, and everything downstream follows
    /// without knowing about crops at all.
    #[test]
    fn a_crop_is_just_a_different_content_rect() {
        let full = Mapping::new(
            area(),
            Rect::from_size(1000.0, 1000.0),
            View::FIT,
            egui::Vec2::ZERO,
        );
        let cropped = Mapping::new(
            area(),
            Rect {
                x0: 250.0,
                y0: 250.0,
                x1: 750.0,
                y1: 750.0,
            },
            View::FIT,
            egui::Vec2::ZERO,
        );
        // The crop is half the picture, so it is drawn twice as large…
        assert!((cropped.scale() / full.scale() - 2.0).abs() < 1e-4);
        // …and the center of the crop is still the center of the window.
        let c = cropped.to_screen(Point::new(500.0, 500.0));
        assert!((c.x - 400.0).abs() < 0.01 && (c.y - 300.0).abs() < 0.01);
    }

    /// The generalized UV map has to agree with `app.rs`'s corner table, or a
    /// cropped rotated picture would sample the wrong pixels.
    #[test]
    fn the_uv_map_reproduces_the_corner_table() {
        use Orientation as O;
        // (display LT, RT, RB, LB) → source corner, from `push_oriented_quad`.
        let a = (0.0, 0.0);
        let b = (1.0, 0.0);
        let c = (1.0, 1.0);
        let d = (0.0, 1.0);
        let table = [
            (O::Normal, [a, b, c, d]),
            (O::FlipH, [b, a, d, c]),
            (O::Rotate180, [c, d, a, b]),
            (O::FlipV, [d, c, b, a]),
            (O::Transpose, [a, d, c, b]),
            (O::Rotate90, [d, a, b, c]),
            (O::Transverse, [c, b, a, d]),
            (O::Rotate270, [b, c, d, a]),
        ];
        let display = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
        for (orientation, want) in table {
            for (i, (u, v)) in display.into_iter().enumerate() {
                let got = display_uv_to_source(u, v, orientation);
                assert_eq!(got, want[i], "{orientation:?} corner {i}");
            }
        }
    }

    /// §6 M6: an animated still is a still, tool for tool — the whole point
    /// is that annotating a gif is not a different editor.
    #[test]
    fn an_animated_still_gets_the_whole_still_toolbar() {
        assert_eq!(
            Media::Animated.toolbar(Tool::Box),
            Media::Still.toolbar(Tool::Box)
        );
        for &tool in Tool::ALL {
            // …every tool a *picture* has, which is all of them but the
            // signature: signing is a document's business (`has_signature`).
            assert_eq!(
                Media::Animated.allows(tool),
                tool != Tool::Signature,
                "{tool:?}"
            );
        }
        assert!(Media::Animated.has_annotations());
        assert_eq!(
            Media::from_kind(dlv_doc::DocKind::AnimatedStill),
            Media::Animated
        );
        // …and it opens on the arrow, like a screenshot does.
        let s = EditState::new(Path::new("/tmp/x.gif"), Media::Animated);
        assert_eq!(s.tool, Tool::Arrow);
        // A sound file has no picture, so it has no tools at all.
        assert!(Media::Audio.toolbar(Tool::Box).is_empty());
        assert!(!Media::Audio.allows(Tool::Arrow));
        assert!(!Media::Audio.has_annotations());
    }

    /// Every tool that draws by dragging a rectangle out of a corner shares
    /// one slot, and the slot is where the toolbar puts whichever of them is
    /// in hand. The **arrow leads** — it is the first row and the default,
    /// because it is most of what anybody draws.
    #[test]
    fn the_shape_slot_holds_the_drawing_tools_and_leads_with_the_arrow() {
        assert_eq!(Tool::SHAPES.first(), Some(&Tool::Arrow));
        for &tool in Tool::SHAPES {
            assert!(tool.is_shape(), "{tool:?}");
        }
        // The hand is not a shape, and neither is the crop or the signature:
        // one is no tool at all and the other two do not lay down ink.
        for &tool in &[Tool::Pan, Tool::Crop, Tool::Signature] {
            assert!(!tool.is_shape(), "{tool:?} must keep its own slot");
        }
        let slot = Media::Still.shape_slot().expect("a still has a shape slot");
        assert_eq!(Media::Still.toolbar(Tool::Pen)[slot], Tool::Pen);
        assert_eq!(Media::Audio.shape_slot(), None);
        // A still opens on the arrow, and so does its shape slot.
        assert_eq!(
            EditState::new(Path::new("/tmp/x.png"), Media::Still).shape,
            Tool::Arrow
        );
        // A shape this document does not have never reaches the slot: a
        // pixelate remembered from a screenshot would be a button that only
        // ever answers with a toast on an SVG.
        assert!(!Media::Drawing.shapes().contains(&Tool::Pixelate));
        assert_eq!(Media::Drawing.toolbar(Tool::Pixelate)[slot], Tool::Arrow);
        assert_eq!(Media::Still.toolbar(Tool::Pixelate)[slot], Tool::Pixelate);
    }

    /// Signing is a **document's** tool — and nothing else's. It is not on the
    /// strip anywhere else, and `n` says why rather than doing nothing.
    #[test]
    fn only_a_document_can_be_signed() {
        assert!(Media::Document.has_signature());
        assert!(Media::Document
            .toolbar(Tool::Arrow)
            .contains(&Tool::Signature));
        for media in [
            Media::Still,
            Media::Animated,
            Media::Video,
            Media::Audio,
            Media::Model,
            Media::Drawing,
        ] {
            assert!(!media.has_signature(), "{media:?}");
            assert!(!media.allows(Tool::Signature), "{media:?}");
            assert!(
                !media.toolbar(Tool::Arrow).contains(&Tool::Signature),
                "{media:?}"
            );
        }
    }

    /// Every tool says what the pointer should look like — the missing cursor
    /// is what made the edit layer feel like a picture you could not touch.
    #[test]
    fn every_tool_names_a_cursor() {
        use egui::CursorIcon;
        assert_eq!(Tool::Pan.cursor(), CursorIcon::Grab);
        assert_eq!(Tool::Text.cursor(), CursorIcon::Text);
        assert_eq!(Tool::Arrow.cursor(), CursorIcon::Crosshair);
        assert_eq!(Tool::Pixelate.cursor(), CursorIcon::Cell);
        // Nothing falls back to the plain arrow: that is the "no tool" answer,
        // and the pan tool is the only slot that means it.
        for &tool in Tool::ALL {
            assert_ne!(tool.cursor(), CursorIcon::Default, "{tool:?}");
        }
    }

    /// The stroke is three presets, and it is measured against the picture —
    /// so the same preset on a photograph four times the size draws an arrow
    /// that *looks* the same.
    #[test]
    fn the_stroke_is_a_preset_measured_against_the_frame() {
        let mut s = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        assert_eq!(s.size, StrokeSize::Medium);
        let hd = Rect::from_size(1920.0, 1080.0);
        let uhd = Rect::from_size(3840.0, 2160.0);
        assert!((s.stroke_width(uhd) / s.stroke_width(hd) - 2.0).abs() < 1e-3);
        assert_eq!(s.style(hd).width, s.stroke_width(hd));

        for _ in 0..5 {
            s.set_size(-1);
        }
        assert_eq!(s.size, StrokeSize::Small);
        let small = s.stroke_width(hd);
        for _ in 0..5 {
            s.set_size(1);
        }
        assert_eq!(s.size, StrokeSize::Large);
        assert!(s.stroke_width(hd) > small);
    }

    #[test]
    fn escape_cancels_innermost_first() {
        let mut s = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        // A menu is the outermost thing of all — Esc shuts it and nothing else.
        s.save_menu_open = true;
        assert!(s.cancel());
        assert!(!s.save_menu_open);
        s.grade_open = true;
        s.text = Some(TextEntry {
            at: Point::default(),
            text: String::new(),
            size: 20.0,
            color: PALETTE[0].1,
            fresh: true,
            editing: None,
        });
        assert!(s.cancel()); // the text field
        assert!(s.text.is_none());
        assert!(s.grade_open);
        assert!(s.cancel()); // the grade panel
        assert!(!s.grade_open);
        assert!(!s.cancel()); // nothing left: Esc leaves edit mode
    }

    #[test]
    fn a_degenerate_op_is_not_pushed_and_costs_no_undo_step() {
        let mut s = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        s.push(AnnotOp::Rect {
            rect: Rect::from_size(0.5, 0.5),
            style: s.style(Rect::from_size(400.0, 300.0)),
            angle: 0.0,
        });
        assert!(s.doc.annots.is_empty());
        assert!(!s.history.can_undo());
        assert!(!s.is_dirty());
    }

    #[test]
    fn pushing_an_op_makes_the_session_dirty_and_undoable() {
        let mut s = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        s.push(AnnotOp::Rect {
            rect: Rect::from_size(50.0, 40.0),
            style: s.style(Rect::from_size(400.0, 300.0)),
            angle: 0.0,
        });
        assert!(s.is_dirty());
        assert!(s.undo());
        assert!(s.doc.annots.is_empty());
        assert!(s.redo());
        assert_eq!(s.doc.annots.len(), 1);
    }

    // ── Annotations on a clip ──────────────────────────────────────────────

    fn clip(now_us: i64) -> EditState {
        let mut s = EditState::new(Path::new("/tmp/x.mp4"), Media::Video);
        s.set_clock(Some(Clock {
            now_us,
            end_us: 10_000_000,
        }));
        s
    }

    fn a_box() -> AnnotOp {
        AnnotOp::Rect {
            rect: Rect::from_size(50.0, 40.0),
            style: Style::default(),
            angle: 0.0,
        }
    }

    /// A mark on a clip is anchored at the playhead and lasts the slider's
    /// duration; a mark on a picture with no clock lasts forever.
    #[test]
    fn an_annotation_on_a_clip_is_anchored_at_the_playhead() {
        let mut s = clip(2_000_000);
        assert_eq!(s.annot_duration_us, ANNOT_DURATION_DEFAULT_US);
        s.push(a_box());
        let span = s.doc.annots[0]
            .shown
            .expect("a clip's mark carries a window");
        assert_eq!((span.start_us, span.end_us), (2_000_000, 7_000_000));

        // The same push on a still is timeless — the image paths do not know
        // about time and must not start carrying one.
        let mut still = EditState::new(Path::new("/tmp/x.png"), Media::Still);
        still.push(a_box());
        assert!(still.doc.annots[0].shown.is_none());
        assert!(still.new_span().is_none());
    }

    /// The slider sets the duration for **future** marks only. Once a window
    /// exists it is a fact about the document.
    #[test]
    fn the_duration_slider_only_reaches_the_next_annotation() {
        let mut s = clip(0);
        s.push(a_box());
        s.set_annot_duration(12_000_000);
        s.clock = Some(Clock {
            now_us: 1_000_000,
            end_us: 10_000_000,
        });
        s.push(a_box());
        assert_eq!(
            s.doc.annots[0].shown.expect("first").duration_us(),
            5_000_000
        );
        assert_eq!(
            s.doc.annots[1].shown.expect("second").duration_us(),
            9_000_000, // clamped to the clip's end, not the twelve asked for
        );
        // …and the slider is held to its own ends.
        s.set_annot_duration(0);
        assert_eq!(s.annot_duration_us, ANNOT_DURATION_MIN_US);
        s.set_annot_duration(i64::MAX);
        assert_eq!(s.annot_duration_us, ANNOT_DURATION_MAX_US);
    }

    /// The playhead running past a mark takes it off the screen — and the
    /// selection with it, because handles on something invisible are handles
    /// on nothing.
    #[test]
    fn the_selection_lets_go_of_a_mark_the_playhead_has_run_past() {
        let mut s = clip(1_000_000);
        s.push(a_box());
        s.select_only(0);
        s.grab = None;
        assert!(s.doc.annots[0].visible_at(s.now_us()));
        s.prune_selection();
        assert_eq!(s.selected, vec![0]);

        s.set_clock(Some(Clock {
            now_us: 9_000_000,
            end_us: 10_000_000,
        }));
        assert!(!s.doc.annots[0].visible_at(s.now_us()));
        s.prune_selection();
        assert!(s.selected.is_empty(), "an invisible mark stayed selected");
        // It is still in the document — out of sight is not deleted.
        assert_eq!(s.doc.annots.len(), 1);
    }

    /// Undo and redo walk a clip's annotations exactly as they walk a still's,
    /// windows and all — the snapshot stack never had to learn about time.
    #[test]
    fn undo_puts_a_clips_annotation_back_with_its_window() {
        let mut s = clip(3_000_000);
        s.push(a_box());
        assert!(s.is_dirty());
        assert_eq!(s.doc.summary(), "1 annotation");
        assert!(s.undo());
        assert!(s.doc.annots.is_empty());
        assert!(s.redo());
        assert_eq!(s.doc.annots[0].shown.expect("window").start_us, 3_000_000);
    }

    /// Clicking the number opens it primed with what it already says; Enter
    /// takes what was typed, Esc and garbage both put the old number back.
    #[test]
    fn the_duration_field_commits_on_enter_and_reverts_on_anything_else() {
        let mut s = clip(0);
        assert!(!s.close_duration_field(true), "nothing open to close");

        s.open_duration_field();
        assert_eq!(
            s.duration_field.as_ref().expect("open").text,
            "5",
            "it opens on the value it is showing"
        );
        s.duration_field.as_mut().expect("open").text = "12".into();
        assert!(s.close_duration_field(true));
        assert_eq!(s.annot_duration_us, 12_000_000);
        assert!(s.duration_field.is_none());

        // Esc: whatever was typed is dropped.
        s.open_duration_field();
        s.duration_field.as_mut().expect("open").text = "3".into();
        assert!(s.close_duration_field(false));
        assert_eq!(s.annot_duration_us, 12_000_000);

        // Committed garbage is the old number too — a field of digits must
        // never quietly mean a number nobody typed.
        s.open_duration_field();
        s.duration_field.as_mut().expect("open").text = "later".into();
        assert!(s.close_duration_field(true));
        assert_eq!(s.annot_duration_us, 12_000_000);

        // …and out of range clamps rather than reverting.
        s.open_duration_field();
        s.duration_field.as_mut().expect("open").text = "900".into();
        assert!(s.close_duration_field(true));
        assert_eq!(s.annot_duration_us, ANNOT_DURATION_MAX_US);
    }

    /// Esc unwinds the field before anything else on the strip — it is the
    /// innermost thing there is — and it is the one field Esc *discards*.
    #[test]
    fn escape_closes_the_duration_field_first() {
        let mut s = clip(0);
        s.grade_open = true;
        s.select_only(0);
        s.open_duration_field();
        s.duration_field.as_mut().expect("open").text = "20".into();
        assert!(s.cancel());
        assert!(s.duration_field.is_none());
        assert_eq!(
            s.annot_duration_us, ANNOT_DURATION_DEFAULT_US,
            "Esc kept it"
        );
        // …and the things under it are still there for the next press.
        assert!(s.grade_open);
    }

    // ── Annotations on a page ──────────────────────────────────────────────

    fn document(page: usize) -> EditState {
        let mut s = EditState::new(Path::new("/tmp/x.pdf"), Media::Document);
        s.set_page(Some(page));
        s
    }

    /// §6 M7: a PDF is a still, tool for tool, minus the one control a
    /// document has no use for.
    #[test]
    fn a_document_gets_every_tool_but_the_grade() {
        // Tool for tool *plus* the signature, which is the one thing a
        // document has that a photograph does not.
        assert_eq!(
            Media::Document.toolbar(Tool::Box),
            vec![Tool::Pan, Tool::Box, Tool::Signature, Tool::Crop]
        );
        for &tool in Tool::ALL {
            assert!(Media::Document.allows(tool), "{tool:?}");
        }
        assert!(Media::Document.has_annotations());
        assert!(!Media::Document.has_grade());
        // …and only two kinds with a picture say no to the grade: a document,
        // whose ink is the file's, and a model, whose shading is the viewer's.
        for media in [Media::Still, Media::Animated, Media::Video] {
            assert!(media.has_grade(), "{media:?}");
        }
        assert!(!Media::Model.has_grade());
        assert!(!Media::Drawing.has_grade());
        assert!(!Media::Audio.has_grade());
        assert_eq!(Media::from_kind(dlv_doc::DocKind::Pdf), Media::Document);
        // A drawing is its own kind of edit (§6 M12) and must not be mistaken
        // for a photograph — the difference is a whole save path.
        assert_eq!(Media::from_kind(dlv_doc::DocKind::Svg), Media::Drawing);
        // It opens on the arrow, like a screenshot does.
        assert_eq!(document(0).tool, Tool::Arrow);
    }

    /// §6 M12: a drawing is a document, tool for tool, minus the **pixelate**
    /// — the one tool whose mark an SVG cannot honestly make, since the words
    /// it covers stay in the markup underneath it.
    #[test]
    fn a_drawing_gets_every_tool_but_the_pixelate() {
        let bar = Media::Drawing.toolbar(Tool::Box);
        assert!(!bar.contains(&Tool::Pixelate), "{bar:?}");
        assert_eq!(bar, vec![Tool::Pan, Tool::Box, Tool::Crop]);
        // The pixelate is dropped from the *shape list* now, which is where it
        // lives — the toolbar never carried it in the first place.
        assert_eq!(Media::Drawing.shape_slot(), Some(1));
        assert_eq!(
            Media::Drawing.toolbar(Tool::Box)[Media::Drawing.shape_slot().expect("a slot")],
            Tool::Box
        );
        assert!(!Media::Drawing.shapes().contains(&Tool::Pixelate));
        assert!(Media::Still.shapes().contains(&Tool::Pixelate));
        for &tool in Tool::ALL {
            assert_eq!(
                Media::Drawing.allows(tool),
                !matches!(tool, Tool::Pixelate | Tool::Signature),
                "{tool:?}"
            );
        }
        // A crop it does have — it is the drawing's viewBox, and that is the
        // least destructive crop in the whole app.
        assert!(Media::Drawing.has_crop());
        assert!(Media::Drawing.has_annotations());
        assert!(!Media::Drawing.has_grade());
        // Neither axis: a drawing has no clock and one page.
        assert!(!Media::Drawing.is_timed());
        assert!(!Media::Drawing.is_paged());
        // And every other kind with pixels keeps the redaction it can make
        // truthfully.
        for media in [
            Media::Still,
            Media::Animated,
            Media::Video,
            Media::Document,
            Media::Model,
        ] {
            assert!(media.has_pixelate(), "{media:?}");
        }
    }

    /// §6 M11: a model is a document, tool for tool, minus the grade **and**
    /// minus the crop — and the crop is the new answer, so it is the one this
    /// asserts hardest.
    #[test]
    fn a_model_gets_every_tool_but_the_grade_and_the_crop() {
        let bar = Media::Model.toolbar(Tool::Box);
        assert!(!bar.contains(&Tool::Crop), "{bar:?}");
        assert_eq!(bar, vec![Tool::Pan, Tool::Box]);
        // The shape slot has not moved: dropping the *last* entry cannot
        // disturb the one at index 1.
        assert_eq!(Media::Model.shape_slot(), Some(1));
        assert_eq!(
            Media::Model.toolbar(Tool::Box)[Media::Model.shape_slot().expect("a slot")],
            Tool::Box
        );
        // It keeps the whole shape list — a model is marked up with arrows and
        // boxes like anything else, and it can be redacted truthfully.
        assert_eq!(Media::Model.shapes(), Tool::SHAPES.to_vec());
        // Every tool but the crop, and the crop is refused by name so `c` can
        // say why rather than doing nothing.
        for &tool in Tool::ALL {
            assert_eq!(
                Media::Model.allows(tool),
                !matches!(tool, Tool::Crop | Tool::Signature),
                "{tool:?}"
            );
        }
        assert!(Media::Model.has_annotations());
        assert!(!Media::Model.has_grade());
        assert!(!Media::Model.has_crop());
        // A model has neither of the two axes a mark can be pinned to: no
        // clock, no pages.
        assert!(!Media::Model.is_timed());
        assert!(!Media::Model.is_paged());
        assert_eq!(Media::from_kind(dlv_doc::DocKind::Model), Media::Model);
        // …and every other picture kind keeps its crop.
        for media in [Media::Still, Media::Animated, Media::Video, Media::Document] {
            assert!(media.has_crop(), "{media:?}");
            assert!(media.toolbar(Tool::Box).contains(&Tool::Crop), "{media:?}");
        }
        assert_eq!(
            EditState::new(Path::new("/tmp/x.stl"), Media::Model).tool,
            Tool::Arrow
        );
    }

    /// A mark made on a page belongs to that page, and to no other — the
    /// paged counterpart of the clip's window, through the same wrapper.
    #[test]
    fn a_mark_on_a_page_belongs_to_that_page() {
        let mut s = document(2);
        assert!(Media::Document.is_paged());
        assert!(!Media::Document.is_timed());
        s.push(a_box());
        assert_eq!(s.doc.annots[0].page, Some(2));
        assert!(s.doc.annots[0].shown.is_none(), "a page has no clock");
        assert_eq!(s.viewing().page, Some(2));
        assert!(s.doc.annots[0].shows(s.viewing()));

        // Turn the page: the mark is still in the document and no longer on
        // screen — and the selection lets go of it, because handles on a page
        // you are not looking at are handles on nothing.
        s.select_only(0);
        s.set_page(Some(1));
        assert!(!s.doc.annots[0].shows(s.viewing()));
        s.prune_selection();
        assert!(s.selected.is_empty());
        assert_eq!(s.doc.annots.len(), 1);

        // A mark made here is this page's.
        s.push(a_box());
        assert_eq!(s.doc.annots[1].page, Some(1));
        assert_eq!(s.doc.annotated_pages(), vec![1, 2]);
    }

    /// Nothing unpaged ever grows a page, which is what keeps every still,
    /// animation and clip untouched by §6 M7.
    #[test]
    fn only_a_document_anchors_a_mark_to_a_page() {
        for media in [Media::Still, Media::Animated, Media::Video, Media::Audio] {
            let mut s = EditState::new(Path::new("/tmp/x"), media);
            // Even told what page it is on — which nothing does — an unpaged
            // document cannot make a paged mark.
            s.set_page(Some(3));
            assert!(s.new_page().is_none(), "{media:?}");
            s.push(a_box());
            assert_eq!(s.doc.annots[0].page, None, "{media:?}");
            assert!(!media.is_paged(), "{media:?}");
        }
    }

    /// Only a clip has a duration to give a mark, so only a clip carries the
    /// number.
    #[test]
    fn only_a_clip_is_timed() {
        assert!(Media::Video.is_timed());
        for media in [Media::Still, Media::Animated, Media::Audio, Media::Document] {
            assert!(!media.is_timed(), "{media:?}");
        }
    }
}
