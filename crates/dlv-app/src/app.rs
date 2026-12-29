//! The shell: winit `ApplicationHandler` owning the render loop, egui painted
//! through egui-wgpu, repaint-on-event when idle (the shape delightvideo's
//! `dv-app/src/app.rs` settled on).
//!
//! M0's job here was §4.1's ordering: map the window, draw *something*
//! immediately, swap the real image in with a short crossfade. M1 adds the
//! interaction core on top of that — the keymap router, the Carousel gesture
//! machine (`gesture.rs`), sibling navigation with a slide transition, and the
//! four overlays in `ui/`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dlv_doc::{DocKind, GradeParams, Meta, Orientation, Siblings};
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::window::{Window, WindowId};

use crate::command::Command;
use crate::edit::grade::GradePreview;
use crate::edit::{annotate, crop, straighten, trim, EditState, Mapping, Tool};
use crate::export::Saver;
use crate::fileops;
use crate::gesture::{self, GestureEvent, Gestures, Vec2, View, WheelUnit};
use crate::graphics::{Gfx, BG};
use crate::keymap::{Chord, Context, Keymap, Lookup, Mods};
use crate::playback::Player;
use crate::rerender::VectorView;
use crate::state::{Doc, Frame, Library, Msg, PageRaster};
use crate::ui;

mod anim;
mod debug_script;
mod first_size;
mod leaving;
mod meta;
mod pdf;
mod save;
mod signatures;
mod store;
mod text;
mod watch;

use anim::AnimState;
use debug_script::{DebugScript, Step, SynthDrag};
use leaving::Leaving;
use meta::{MetaAsk, MetaReader};
use pdf::{FieldEntry, FieldPress, LinkPress, PageField, PageScrub};
use save::{Dest, PendingSave};
use store::StoreLink;

/// The window size for content whose dimensions are not known up front (see
/// `first_size`). A compositor rule can still override any requested size.
/// How many trash positions [`App::trashed_at`] keeps.
const TRASHED_AT_KEPT: usize = 16;

const WINDOW_SIZE: (f64, f64) = (875.0, 600.0);

/// Wayland app_id — also the class the `+floating-window` tag rule matches.
const APP_ID: &str = "delightviewer";

/// §4.1's crossfade budget. Short enough to read as "it was always there",
/// long enough that a placeholder→full-resolution swap doesn't snap.
const CROSSFADE: Duration = Duration::from_millis(80);

/// How long the `n / total` position indicator lingers after a navigation.
///
/// Long enough to be *read* rather than glimpsed: arrowing through a folder
/// four files a second, 1.4 s meant the number was on its way out before the
/// eye had left the picture. Three seconds still clears itself well before it
/// starts feeling like chrome, and `i` pins it up permanently when it should
/// be (`ui::info`).
const POSITION_LINGER: Duration = Duration::from_millis(3000);

/// …and how much of that linger is the leaving.
///
/// The number used to fade linearly across the whole three seconds, which meant
/// three seconds of frames to move an alpha nobody could see move — and an idle
/// viewer that had just been arrowed to a picture went on burning the GPU long
/// after it had settled. It holds, then it goes: opaque for the first two and a
/// half seconds (one scheduled wake-up, no frames in between), and a half
/// second of actual fade at frame rate. Reading it is easier for the same
/// reason it is cheaper — a number at full strength is a number, and a number
/// at 60 % is a number that is arguing with the picture.
const POSITION_FADE: Duration = Duration::from_millis(500);

/// How long the zoom percentage lingers after the zoom changes. Its fade is
/// [`POSITION_FADE`] — one leaving, so the two numbers go the same way.
///
/// Shorter than the position's three seconds, because it is a different kind of
/// answer: `3 / 42` is where you *are*, and you go on wanting it while you look
/// at the picture; `240%` is what the last notch did, and it is spent the moment
/// it has been read. A wheel roll is two dozen of these in a row, and one that
/// outstayed the gesture by three seconds would have stopped being transient.
const ZOOM_LINGER: Duration = Duration::from_millis(1200);

/// How many files PgUp/PgDn move. A page of a folder, in the absence of a grid
/// to count rows off — enough that it is a jump and not a stutter.
const JUMP_STEP: i32 = 10;

/// The play/pause flash: how long the glyph that confirms a click on the video
/// stays on screen, growing and fading as it goes.
///
/// A click on a screen recording of a mostly-static window changes nothing
/// visible for a second or more, so the only feedback the press had was the
/// video eventually starting — which reads as "did that register?" every time.
/// This is the answer every video player on the machine gives, and it is worth
/// exactly as much here.
const PLAY_FLASH: Duration = Duration::from_millis(420);

/// How long a transport key pressed before the controller existed is held for
/// replay. Long enough to cover opening a file — a hardware-decoder probe and a
/// trial decode, a few hundred milliseconds on a cold cache — and short enough
/// that a key from a file that never finished opening is dropped rather than
/// firing much later against something the user has moved on from.
const PENDING_TRANSPORT_MAX_AGE: Duration = Duration::from_millis(2000);

/// How long the seek handle takes to spring back after a drag has stretched it
/// past the end of the track (delightstack `Range`'s release).
const SCRUB_SPRING: Duration = Duration::from_millis(420);

/// How long the pointer has to stay down before it means "show me the file the
/// way it is on disk" rather than a click.
///
/// Comfortably past `gesture::TAP_DURATION` (150 ms), which is what keeps the
/// two readings of the same press apart: a click on a video plays or pauses
/// it, and a *hold* on anything peels the edits off so the before and the
/// after can be compared without saving either.
const BYPASS_HOLD: Duration = Duration::from_millis(220);

/// How long a toolbar button with a menu behind it has to be held before the
/// menu is what the press meant. Photoshop's tool groups, and the same number
/// they use: long enough that a click is never mistaken for a hold, short
/// enough that the hold does not feel like waiting.
const MENU_HOLD: Duration = Duration::from_millis(320);

/// A press on the annotation-duration number, from the moment it went down.
/// The same press means two things — a scrub or a click that opens the field —
/// and `moved` is which one it has turned out to be.
/// See `App::after_develop`.
#[derive(Debug, Clone, Copy, PartialEq)]
enum AfterDevelop {
    Grade,
    Tool(Tool),
    /// `Ctrl`+`Shift`+`v` from view mode: the copied look, onto the session
    /// the develop opens.
    PasteLook,
}

/// The source pixel a point on the picture lands on: `p` in the display grid
/// (the file's tag and the edit's own turn composed, `orientation`) of a
/// `w × h` source, taken back through the turn. `None` off the picture.
fn display_to_source(
    p: dlv_doc::edit::Point,
    w: u32,
    h: u32,
    orientation: Orientation,
) -> Option<(u32, u32)> {
    let (dw, dh) = orientation.apply_to_size(w.max(1), h.max(1));
    let (dw, dh) = (dw as f32, dh as f32);
    if !(p.x >= 0.0 && p.y >= 0.0 && p.x < dw && p.y < dh) {
        return None;
    }
    let (u, v) = orientation.source_uv(p.x / dw, p.y / dh);
    let x = ((u * w as f32).floor().max(0.0) as u32).min(w.max(1) - 1);
    let y = ((v * h as f32).floor().max(0.0) as u32).min(h.max(1) - 1);
    Some((x, y))
}

struct DurationScrub {
    from_x: f32,
    from_us: i64,
    moved: bool,
}

/// One `↑`/`↓` step on a clip's gain, in decibels, and the range it is held
/// to. A decibel is the unit the ear hears in; ±24 is as far as any sane
/// recording needs pushing and −30 is quiet enough to be a fade to nothing.
const GAIN_STEP: f32 = 1.0;
const GAIN_MIN: f32 = -30.0;
const GAIN_MAX: f32 = 24.0;

/// The command that reaches for a tool. The context menu offers tools as rows,
/// and a row *is* a command here — which is what makes the key beside it come
/// from the keymap rather than from a second table that could drift.
/// A page out of the cache, as something the draw can put on screen. The
/// handle is `None` for the same reason a video frame's is: the texture's life
/// belongs to `PageCache`, and this is only an id with a shape.
fn page_texture(page: crate::rerender::PageTexture) -> Texture {
    Texture {
        _handle: None,
        id: page.id,
        size: page.size,
        orientation: page.orientation,
        user: Orientation::Normal,
    }
}

fn tool_command(tool: Tool) -> Command {
    match tool {
        Tool::Pan => Command::ToolPan,
        Tool::Arrow => Command::ToolArrow,
        Tool::Box => Command::ToolBox,
        Tool::Ellipse => Command::ToolEllipse,
        Tool::Highlight => Command::ToolHighlight,
        Tool::Pen => Command::ToolPen,
        Tool::Text => Command::ToolText,
        Tool::Signature => Command::ToolSignature,
        Tool::Pixelate => Command::ToolPixelate,
        Tool::Crop => Command::ToolCrop,
    }
}

/// Does this control act on release, because holding it means something else?
fn defers_to_hold(hit: ui::editbar::Hit) -> bool {
    match hit {
        // The crop joins them since §6 M15: press it and it is the crop, hold it
        // and it is the rotate list.
        ui::editbar::Hit::Tool(tool) => {
            tool.is_shape() || tool == Tool::Signature || tool == Tool::Crop
        }
        ui::editbar::Hit::Save => true,
        _ => false,
    }
}

/// One uploaded image plus the display transform it wants.
///
/// `_handle` is `Some` for pixels egui owns (a decoded still, an animation
/// frame) and `None` for a texture registered with the renderer by hand — a
/// video frame converted by `video.rs`. It is never read: holding it is what
/// keeps egui's texture alive. Everything downstream draws `id`, so a video
/// frame and a JPEG are the same thing to the view transform (§6 M2).
struct Texture {
    _handle: Option<egui::TextureHandle>,
    id: egui::TextureId,
    /// Source pixel size, *before* orientation.
    size: (u32, u32),
    /// What the *file* asked for — its EXIF tag, or `Normal` for everything
    /// that arrives upright (an animation, a video frame, a page).
    orientation: Orientation,
    /// What the **edit** asked for on top of it (§6 M15): the user's rotation
    /// and flips, restated onto every live texture once a frame by
    /// `App::sync_user_orientation`.
    ///
    /// Two fields rather than one composed value because the two have different
    /// lifetimes: the file's tag is a fact about the pixels behind `id` and is
    /// set when the texture is made, and this changes on a keystroke. A texture
    /// whose pixels are *already* turned — the preview bake's — keeps this
    /// `Normal`, which is the whole reason it is a separate field.
    user: Orientation,
}

impl Texture {
    /// The one transform, composed — the file's tag with the edit's on top.
    fn effective(&self) -> Orientation {
        self.orientation.then(self.user)
    }

    fn display_size(&self) -> Vec2 {
        let (w, h) = self.effective().apply_to_size(self.size.0, self.size.1);
        Vec2::new(w as f32, h as f32)
    }
}

/// How long a sleeve takes to arrive, once its pixels are on the GPU.
///
/// Longer than [`CROSSFADE`], and on purpose: that one is a *swap*, where two
/// pictures of the same thing trade places and the job is to hide the seam.
/// This is an arrival into an empty slot, where there is no seam to hide and a
/// snap would read as a glitch. 200 ms is the length of a thing appearing
/// because it just finished, rather than a thing being revealed.
const COVER_FADE: Duration = Duration::from_millis(200);

/// A song's sleeve, on the GPU (§4.6).
///
/// Not a [`Texture`]: that type carries the view transform — the file's EXIF
/// tag, the edit's rotation — and a sleeve has neither. It is drawn in its own
/// slot, aspect-fit, and it does not slide, zoom or fall with the gestures,
/// because the waveform beside it does not either and the two must not come
/// apart mid-swipe.
struct Cover {
    /// Which song this belongs to. Checked every frame, so navigating away
    /// drops the texture rather than drawing it over the next file.
    path: PathBuf,
    /// Held, not read — it is what keeps egui's texture alive.
    handle: egui::TextureHandle,
    /// Source pixel size, for the aspect fit.
    size: (u32, u32),
    /// When it reached the GPU, which is when its fade starts.
    shown_at: Instant,
}

/// Which scrubber a press claimed — the trim strip, the transport's position
/// bar, or the audio waveform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scrub {
    Transport,
    Waveform,
}

/// **What a camera drag on a model is doing** — see `App::model_pointer` for
/// the button map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Camera {
    Orbit,
    Pan,
    Zoom,
}

impl Camera {
    /// Shift swaps orbit and pan, so the middle button and the right button
    /// each reach both and neither is the one you have to remember. Zoom is
    /// only ever reached *through* Shift, so it has nothing to swap with.
    fn flipped(self, shift: bool) -> Camera {
        match (self, shift) {
            (Camera::Orbit, true) => Camera::Pan,
            (Camera::Pan, true) => Camera::Orbit,
            (other, _) => other,
        }
    }
}

/// How far a Shift+left drag dollies, per point of vertical travel, in the
/// units [`mesh::Orbit::dolly`] takes from the wheel. Tuned so a drag of about
/// half the window doubles the distance — near enough to a handful of notches
/// that the two zooms feel like the same control.
const DRAG_DOLLY_RATE: f32 = 0.35;

/// How far the right button may travel and still count as a click rather than
/// a pan, in points of Manhattan distance. The gesture machine's own commit
/// threshold is 10 px; this is the same idea for the button it does not read.
const CLICK_SLOP: f32 = 6.0;

/// **Who the pointer belongs to this frame**, decided once before any layer is
/// asked for it (2026-08-08).
///
/// The cards already own the keyboard — a key pressed with Save-as up goes to
/// Save-as and to nothing else — and this is the same rule for the hand. It has
/// to be decided *above* the layers rather than inside them, because the layer
/// that leaked is the one that answers first: `model_pointer` claims every drag
/// on a model before the gesture machine ever runs, so a card that only blocked
/// the machine (which is what "return true from `edit_pointer`" does) stopped a
/// pan behind a still and left the orbit turning behind a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PointerOwner {
    /// The help sheet, the right-click menu, or the press a modal swallowed:
    /// **nothing** reads the pointer, the card layer included.
    Blocked,
    /// A card is up — Save-as, the signature pad, the rename field, the
    /// unsaved-edits confirm. `edit_pointer` answers it and every view layer
    /// under it is skipped.
    Card,
    /// Nothing is up, so the view layers take their usual turn.
    View,
}

impl PointerOwner {
    /// `blocking` is the help sheet / the menu / a swallowed press; `card` is
    /// any of the four modal cards. Blocking wins, because the sheet and the
    /// menu are drawn over everything including a card.
    fn of(blocking: bool, card: bool) -> PointerOwner {
        match (blocking, card) {
            (true, _) => PointerOwner::Blocked,
            (false, true) => PointerOwner::Card,
            (false, false) => PointerOwner::View,
        }
    }

    /// Do the layers under an overlay get the pointer at all — the page number,
    /// the form fields, the print strip, **the orbit camera**, the scrubber and
    /// the gesture machine?
    fn reaches_view(self) -> bool {
        matches!(self, PointerOwner::View)
    }

    /// Nothing at all reads it, not even the card layer.
    fn blocks_all(self) -> bool {
        matches!(self, PointerOwner::Blocked)
    }
}

/// What takes the keyboard whole (`App::key_taker`): a field being typed in,
/// or a card or sheet that reads its own keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyTaker {
    GradeTyping,
    Rename,
    PageField,
    FormField,
    SaveAs,
    Print,
    SignaturePad,
    CropField,
    EditField,
    Help,
    Find,
    Password,
}

/// Preview mode's answer to "what would this file look like if I saved it".
///
/// The edit-mode preview is a *live* one — the grade through a GPU pass, the
/// annotations painted by egui over the picture, the crop as a different
/// content rectangle — because it has to keep up with a drag. That preview is
/// honest about geometry and color and deliberately approximate about one
/// thing: `Pixelate` draws as a shaded grid, since mosaicking the texture
/// would cost a readback for something a person aiming a rectangle only needs
/// the *shape* of.
///
/// Preview mode has no drag to keep up with, so it can afford the real answer:
/// the exact CPU bake the save runs (`dlv_doc::save::bake`), uploaded as a
/// texture. Same function, so the preview and the file cannot disagree — and
/// the pixelation is the genuine mosaic, not a picture of one.
struct PreviewBake {
    path: PathBuf,
    /// The document these pixels were baked from. `EditDoc` is `PartialEq`, so
    /// "is this still current" is a comparison rather than a hash.
    doc: dlv_doc::edit::EditDoc,
    texture: Texture,
}

/// Is this drawing gzipped? A `.svgz` is a drawing whose *source* is not text
/// (§6 M12), so it is refused at the gate rather than at the save: nobody
/// should spend five minutes annotating a file that cannot take a mark.
///
/// The two magic bytes decide it, not the extension — a `.svg` that is really
/// gzip is a file yazi will hand over just as happily.
fn is_compressed_svg(path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 2];
    match file.read_exact(&mut magic) {
        Ok(()) => dlv_doc::svgsave::is_compressed(&magic),
        Err(_) => false,
    }
}

/// The Save-as format name (or names) an `s` chord asks for.
///
/// `s w` is the only chord with two, and they are not alternatives so much as
/// one idea with two spellings: **the web's format for this file**, which is
/// WebP for a picture and WebM for a clip. The first one this document can
/// actually produce wins (`App::export_name`).
fn export_names(cmd: Command) -> &'static [&'static str] {
    match cmd {
        Command::ExportPng => &["png"],
        Command::ExportJpeg => &["jpeg"],
        Command::ExportAvif => &["avif"],
        Command::ExportGif => &["gif"],
        Command::ExportMp4 => &["mp4"],
        Command::ExportWeb => &["webp", "webm"],
        Command::ExportPdf => &["pdf"],
        Command::ExportSvg => &["svg"],
        _ => &[],
    }
}

/// A chord that names a *format* — the eight that go through the Save-as
/// card's own picker, and therefore the eight that can be inapplicable.
fn is_export_format(cmd: Command) -> bool {
    !export_names(cmd).is_empty()
}

/// Every `s` chord that writes something, which is the list the router opens a
/// save session for and refuses on a blank window.
fn is_export(cmd: Command) -> bool {
    is_export_format(cmd)
        || matches!(
            cmd,
            Command::ExportClipboard | Command::ExportRepeat | Command::ExportReveal
        )
}

/// What the command line asked the session to start as (`--edit`, `--info`,
/// `--autoplay`, and a stdin screenshot's two paths). Parsed in `main`,
/// applied here — the flags that need a document wait for the first one.
#[derive(Debug, Default)]
pub struct LaunchOptions {
    pub edit: bool,
    pub info: bool,
    pub autoplay: bool,
    /// `delightviewer -`: (the kept file being viewed, the screenshots-folder
    /// path its default save goes to instead).
    pub screenshot: Option<(PathBuf, PathBuf)>,
}

pub struct App {
    siblings: Siblings,
    library: Library,
    gfx: Option<Gfx>,

    /// yazi's cached preview of the *first* file, if it landed.
    placeholder: Option<Texture>,
    /// The file currently on screen.
    image: Option<Texture>,
    /// The file being slid away from, kept alive for the slide transition.
    outgoing: Option<Texture>,
    /// The prev/next stills, uploaded ahead of need so a swipe reveals the
    /// real neighbor sliding in beside the current file — the Carousel's
    /// adjacent slides, which are what make the drag read as one strip.
    neighbors: Vec<(PathBuf, Texture)>,
    /// The prev/next **stand-ins**, for the neighbors the decode pool will not
    /// warm: a video's yazi thumbnail, a PDF's warmed first page
    /// (`state::warm_neighbor`). Kept apart from `neighbors` on purpose —
    /// these are not the file's own pixels, so they may be drawn in the ghost
    /// slab but must never be *promoted* into `image`, which would leave a
    /// blurry copy standing where the real picture belongs.
    ghosts: Vec<(PathBuf, Texture)>,
    /// Set when a navigation promoted a neighbor's texture into `image`, so
    /// the upload path can skip re-uploading the identical pixels.
    promoted: Option<PathBuf>,
    /// Frames waiting for the next redraw (textures need an egui context).
    pending_placeholder: Option<(PathBuf, Arc<Frame>)>,
    pending_doc: Option<(PathBuf, Doc)>,
    /// Finished page rasters waiting to become textures. Uploaded inside the
    /// frame, like everything else — a raster can land before there is a `Gfx`
    /// at all (§4.1: the worker starts before the window does).
    pending_pages: Vec<(PathBuf, PageRaster)>,

    /// Video/audio transport (§4.6). Built on the first temporal file and kept
    /// afterwards — the cpal device and the controller thread cost ~25 ms.
    player: Option<Player>,
    /// The MPRIS service (`mpris.rs`), so playerctl, a Waybar module and the
    /// hardware media keys can drive the transport. Started on the first
    /// temporal file, for `Player`'s reason: a session of photographs has no
    /// use for a bus connection and should not pay for one.
    mpris: Option<crate::mpris::Mpris>,
    /// What the bus has asked for, waiting for the frame that can run it — a
    /// command needs the frame's `Input`, and a media key arrives between
    /// frames like any other worker's message.
    mpris_actions: Vec<crate::mpris::Action>,
    /// An animated still, looping (§4.2). No transport, by design.
    anim: Option<AnimState>,
    /// The open PDF or SVG: pages, the density debounce and the page-texture
    /// LRU (§4.4).
    vector: Option<VectorView>,
    /// The open 3D model: the mesh, the orbit camera and the pipeline that
    /// draws it (§6 M11). What it puts on screen goes into `image` like any
    /// other picture, which is what buys the slide, the crossfade, the
    /// annotation mapping and the screenshot hook for nothing.
    model: Option<crate::mesh::ModelView>,

    /// The edit session (§4.5). Kept across a `Tab` out of edit mode so
    /// re-entering shows the same edits; dropped when the file changes.
    edit: Option<EditState>,
    edit_mode: bool,
    /// `--edit` / `--autoplay`, waiting for the first document to land — a
    /// mode cannot be entered and a clip cannot play before there is a
    /// document to enter it for. Consumed together on the first install, and
    /// dropped by a navigation: the flags describe the *launch* file.
    launch_edit: bool,
    launch_autoplay: bool,
    /// A video installed its metadata but its first frame has not come out of
    /// the player yet. `swapped_at` — the placeholder's crossfade — waits for
    /// that frame: starting it at install faded the placeholder into the
    /// *file name* for the gap between the two, a flash of text standing in
    /// for a picture that was about to arrive.
    video_swap_pending: bool,
    /// A stdin screenshot session (`delightviewer -`): the kept file that was
    /// actually opened, and the path its *default* save is redirected to —
    /// the screenshots folder, under the timestamped name the kept file
    /// already wears. `Some` is also what arms Enter as copy-and-quit.
    screenshot: Option<(PathBuf, PathBuf)>,
    /// The annotations a kept screenshot has on disk (`App::write_marks`).
    marks_on_disk: Vec<dlv_doc::edit::Annot>,
    /// The graded copy of the picture, when the grade is not the identity.
    /// `_handle: None` — `GradePreview` owns its lifetime, exactly as
    /// `rerender::PageCache` owns a page's.
    graded: Option<Texture>,
    grade_preview: Option<GradePreview>,
    /// The RAW being developed for edit mode, from `Tab` until its answer
    /// lands (`Library::develop`). One at a time, and only ever the file on
    /// screen: an answer for anything else is dropped where it arrives.
    developing: Option<PathBuf>,
    /// A develop that has landed for the file on screen, waiting for the
    /// frame that can upload it — every upload in this app is inside one.
    pending_develop: Option<(PathBuf, crate::state::Developed)>,
    /// What the key that started the develop asked for beyond edit mode
    /// itself — the grade panel for `g`, a tool for `c` — honored when the
    /// develop lands (`edit_on_develop`). A plain `Tab` asks for nothing more.
    after_develop: Option<AfterDevelop>,
    /// RAWs that `dlv_doc::rawdev` has already said no to this session. Edit
    /// mode opens on their camera preview without asking again, so the
    /// toast giving the reason is said once per file and not on every `Tab`.
    undevelopable: std::collections::HashSet<PathBuf>,
    /// The save worker, built on the first save (§6 M4's job pattern).
    saver: Option<Saver>,
    /// The preview-bake worker, built on the first preview bake of the
    /// session — same pattern, and for the same reason: the bake is the save's
    /// own, and the save has never been allowed on the event loop either.
    baker: Option<crate::export::PreviewBaker>,
    /// A finished bake waiting for a texture. It arrives on the worker's
    /// wakeup, where there is no `egui::Context` to upload through, so it is
    /// picked up by the next `tick_preview_bake`.
    pending_bake: Option<crate::export::BakeDone>,
    /// The Save-as dialog (§5 `S`), when it is up.
    saveas: Option<ui::saveas::SaveAs>,
    /// The Print card (`Ctrl`+`p`), when it is up. Its sibling in every way
    /// that matters: modal, keyboard and pointer both, and never up at the
    /// same time as Save-as.
    print_dialog: Option<ui::printdialog::PrintDialog>,
    /// The adopt-a-signature modal (§6 M9), when it is up.
    sigpad: Option<ui::signature::Pad>,
    /// Every adopted signature, oldest first — read from the XDG data
    /// directory the first time anything asks for one, and appended to by an
    /// adoption. `None` until then: it is a directory read of a handful of
    /// tiny files, which is nothing at `Tab` and is not nothing on the
    /// cold-start path §4.1 exists to protect.
    signatures: Option<Vec<dlv_doc::Signature>>,
    /// A navigation held up by unsaved edits, waiting for `s` / the same
    /// navigation again / `Esc`, and the moment the question went up — it
    /// expires *with its own toast* ([`ui::toast::CONFIRM_LIFETIME`]), because
    /// a question nobody can see must not still be rebinding keys. Expiring
    /// unanswered is the Esc answer: stay, keep the edits.
    nav_confirm: Option<(Leaving, Instant)>,
    /// The window was asked to close while a save was running: it closes when
    /// the save has landed (`App::finish_save`).
    quit_after_save: bool,
    /// A departure held until the session's saves land (`App::guard_departure`).
    /// It does not expire: it goes when the last of them lands, and is
    /// dropped when one fails or is called off.
    held_leave: Option<Leaving>,
    /// The saves submitted and not yet answered, oldest first
    /// (`App::submit_save`).
    pending_saves: Vec<PendingSave>,
    /// When a kept screenshot's annotations last failed to be written, while
    /// they are still not on disk (`App::write_marks`).
    marks_failed: Option<Instant>,
    /// The edit sessions of files being trashed, until the trash says the
    /// file is gone. A trash that fails brings the file back with its edits.
    trashing: Vec<crate::edit::EditState>,
    /// Where each trashed file sat in the list, so an undo in a list whose
    /// order came with it puts the file back there. The newest few only.
    trashed_at: Vec<(PathBuf, usize)>,
    /// `D` asked once and is waiting for the second `D` (or the toast's
    /// button) that makes the delete real. Same clock, same rule: the toast
    /// and the armed state expire together, and expiry means "no".
    delete_confirm: Option<Instant>,
    /// Preview mode's baked picture: the file as it *would be* saved, pixels
    /// and all (§the preview-shows-the-edit rule). `None` until something is
    /// edited, and rebuilt only when the document it was baked from changes.
    preview_bake: Option<PreviewBake>,
    /// A press being held down, and where it started — the hold that peels the
    /// edits back off (`BYPASS_HOLD`).
    press_started: Option<(Instant, egui::Pos2)>,
    /// True while that hold is live: show the source, not the edit.
    bypass: bool,
    /// A scripted drag in flight (`DLV_DEBUG_CMDS` `drag=`, §8).
    synth: Option<SynthDrag>,
    /// A scripted **hand** drag in flight (`handdrag=`, §8) — the one that is
    /// written into `gesture::Input` so every layer sees it, and where its
    /// pointer was last frame, which is what a delta is made of.
    hand: Option<SynthDrag>,
    hand_last: Option<egui::Pos2>,
    /// The scrubber a press landed on, if any. It keeps the pointer for the
    /// whole drag — the Range's `setPointerCapture` — so a scrub that wanders
    /// off the strip keeps seeking instead of turning into a swipe.
    scrub: Option<Scrub>,
    /// Where the transport's controls landed last frame: the seek bar is the
    /// only part that scrubs, and the play glyph is a button in its own right.
    transport_hits: Option<ui::transport::Hits>,
    /// The Range's rubber band on the seek handle: how far past the end of the
    /// track the drag has pulled it, and — once let go — the spring that puts
    /// it back (`ui::transport::Grab`).
    scrub_overshoot: f32,
    scrub_spring: Option<(f32, Instant)>,

    /// When the real image started fading in.
    swapped_at: Option<Instant>,
    /// The sleeve of the song on screen, once its thread has answered and the
    /// frame has had a chance to upload it (§4.6).
    cover: Option<Cover>,
    error: Option<String>,

    gestures: Gestures,
    keymap: Keymap,
    /// Chords typed so far in an unfinished sequence (`s` waiting for its
    /// second letter), and when the first of them was pressed — which is what
    /// the helper modal's delay is measured from, so a fast `s s` never
    /// flashes a card nobody was going to read.
    pending_chords: Vec<Chord>,
    pending_chords_at: Option<Instant>,
    /// The modifiers on the keystroke being executed. delightvideo's
    /// `key_mods`, and for the same reason: the crop nudge is one command
    /// whose *step* is the modifier, so the router has to be able to see it.
    key_mods: Mods,

    /// **Loop what is playing** (`L`). A switch that belongs to the sitting
    /// rather than to the file, exactly like the mute: nothing is written and
    /// nothing is remembered, and it applies to whichever transport is on
    /// screen — a clip, an audio file, or a print's own clock.
    looping: bool,
    /// The format the last `s` chord exported, for `s .` to repeat. The
    /// *chord*, not the settings, because the settings a chord uses are the
    /// format's own defaults and are therefore already in it.
    last_export: Option<Command>,

    /// Is the info bar switched on? A *setting*, not a mode: it survives
    /// navigation and it survives a trip through edit mode, where it is hidden
    /// rather than turned off (the toolbar wants the top of the window, and
    /// coming back from edit mode to a bar you did not put away would be the
    /// app changing your mind for you).
    info_open: bool,
    /// Is the **expanded** panel open (`I`)? A setting beside `info_open` and
    /// for its reason: it follows navigation and shows the next file's facts,
    /// because "keep telling me about these" is the question it answers.
    ///
    /// Independent of the bar. The bar is a sentence you glance at and this is
    /// a table you read, and either is a reasonable thing to want on its own —
    /// so `I` does not imply `i`, and putting the bar away does not take the
    /// panel with it.
    details_open: bool,
    /// What goes behind a picture with transparency in it (§6 M12) — a
    /// setting, like the info bar: it survives navigation, because "show me
    /// the alpha" is a thing you turn on for a folder of icons and not for one
    /// of them.
    bg: Background,
    /// Whether the file on screen has any transparency, remembered per path so
    /// the answer is one pass over the pixels and not one per frame.
    transparency: Option<(PathBuf, bool)>,
    /// Where the pointer was this frame, in screen points — what the info
    /// bar's date tooltip is hit-tested against, and the one thing
    /// `draw_overlays` needs that it does not otherwise have.
    pointer_pos: Option<egui::Pos2>,
    /// The open right-click menu, if any (`ui::menu`).
    menu: Option<ui::menu::Menu>,
    /// How far the right button has traveled since it went down, while the
    /// menu is waiting for the release to decide whether the drag was a pan or
    /// a click. `None` whenever the menu opens on the press instead.
    secondary_travel: Option<f32>,
    /// A click that toggled playback: when, and what it turned it into. The
    /// flash drawn over the middle of the picture (`PLAY_FLASH`).
    play_flash: Option<(Instant, bool)>,
    /// Set when a press dismissed a modal, cleared when that press is let go.
    ///
    /// The press is spent on the dismissal; without this the *release* lands
    /// on whatever the modal was covering, so clicking a help sheet away could
    /// also press the button that happened to be under the scrim.
    swallow_press: bool,
    help: ui::help::Help,
    rename: Option<ui::rename::Rename>,
    toasts: ui::toast::Toasts,
    meta: Option<Meta>,
    /// The worker that reads it (§4.1's "nothing heavy on the swipe"). Built
    /// on the first file, because every file wants one.
    meta_reader: Option<MetaReader>,
    navigated_at: Option<Instant>,
    /// The zoom readout: the whole percent of source pixels the view is at, and
    /// the fit scale it was measured against.
    ///
    /// The second half is what tells a *zoom* from a change of content: the fit
    /// scale moving means the picture under the view changed size (a new file, a
    /// crop being dragged), and the percentage moved without anyone asking.
    zoom_readout: Option<(u32, f32)>,
    /// When the readout last changed — `ZOOM_LINGER` from here it is gone.
    zoom_shown_at: Option<Instant>,

    /// A page turn whose raster has landed and whose slide has not started yet
    /// (the slide needs the frame's `Input`, the upload does not).
    page_turned: Option<(i32, bool)>,
    /// Does the page turn that is waiting for its raster deserve a slide? Only
    /// a **swipe** does (§6 M7's review pass): a key and a typed number are
    /// asking to *be* somewhere, not to travel there, and the file's own
    /// left/right keys have always switched with no transition at all.
    page_turn_slides: bool,
    /// The pages either side of the one on screen, when the cache holds them
    /// (§6 M7's review pass). They exist so the vertical swipe carries both
    /// pages at once, the way the horizontal one carries both files.
    page_above: Option<Texture>,
    page_below: Option<Texture>,
    /// A page typed into the number field and not yet jumped to. The field is
    /// drawn from a `Ui` and the page machinery needs the frame's `Input`, so
    /// the two are one frame apart — which is how the *committed* number gets
    /// out of the widget and into the document at all.
    page_jump: Option<usize>,
    /// egui's device scale, cached so the re-render can size a raster in
    /// *physical* pixels outside a frame closure.
    pixels_per_point: f32,

    debug: Option<DebugScript>,
    quit: bool,

    /// The toolbar's hover and press fades (`delightful-ui` §3, §4).
    hovers: ui::hover::Hovers,
    /// What the pointer is over on the toolbar this frame.
    bar_hot: Option<ui::editbar::Hit>,
    /// What it is over on the crop tool's angle ruler (`edit::straighten`).
    ruler_hot: Option<straighten::RulerHit>,
    /// The crop's aspect lock as the user left it (`layout::CropAspect`),
    /// read from `layout.json` the first time the crop tool is picked up.
    crop_aspect: Option<crate::layout::CropAspect>,
    /// The loupe over the picture while the grade panel is open, and the
    /// selection a mouse drag there draws (`ui::loupe`).
    loupe: ui::loupe::Loupe,
    /// A press being held on the toolbar: what it landed on, when it started,
    /// and whether holding it has already opened that control's dropdown.
    bar_press: Option<(ui::editbar::Hit, Instant, bool)>,
    /// A press being held on the annotation-duration number: where it started,
    /// what the value was then, and whether it has traveled far enough to be
    /// a scrub rather than a click.
    duration_scrub: Option<DurationScrub>,
    /// The same press, on the page number in the corner (§6 M7). It lives on
    /// the app rather than on an edit session because the control does: a page
    /// is turned while a document is *read*, and view mode has no session.
    page_scrub: Option<PageScrub>,
    page_field: Option<PageField>,
    /// Is the pointer over the page number? One frame's answer, for its hover
    /// fade and its tooltip.
    page_hot: bool,
    /// The form field the pointer is on this frame, as an index into the page's
    /// placed fields — and its fade, which is keyed by the same index. A page
    /// turn rebuilds the list, and a fade left over from the page before is a
    /// glow on a box that is no longer there, so [`App::form_pointer`] clears
    /// them together.
    field_hot: Option<usize>,
    field_hovers: ui::hover::Hovers<usize>,
    field_press: Option<FieldPress>,
    /// And the same three for the document's own links (`ui::links`), on their
    /// own tracker: a link and a field are both keyed by where they are on the
    /// page, so one shared tracker would let a link inherit a field's fade.
    link_hot: Option<usize>,
    link_hovers: ui::hover::Hovers<usize>,
    link_press: Option<LinkPress>,
    /// The field being typed into, and the combo list that is open. Never both:
    /// they are two spellings of the same act, and each closes the other.
    field_entry: Option<FieldEntry>,
    field_choices: Option<ui::formfill::Choices>,
    /// Where a finished scripted drag (§8) left its pointer, so the chrome
    /// under it stays warm for the screenshot. `None` whenever a real pointer
    /// is in the window, which is every session but a scripted one.
    synth_rest: Option<egui::Pos2>,
    /// The page a reloading document should open on — set by an overwrite,
    /// which re-reads the file under a reader who has not moved.
    restore_page: Option<usize>,
    /// The cursor whatever claimed the pointer this frame asked for. `None`
    /// falls back to the gesture layer's own answer (`frame`).
    cursor: Option<egui::CursorIcon>,
    /// The open PDF's text: the pages' layers and the selection.
    page_text: text::TextState,
    /// The find card, while it is up.
    find: Option<text::Find>,
    /// The card a protected PDF asks for its password with.
    password: Option<ui::password::Card>,
    /// A password try waiting for its answer.
    unlocking: Option<text::Unlock>,

    /// Deadline for the next scheduled repaint (repaint-on-event policy).
    repaint_at: Option<Instant>,
    /// The open file and its folder, as last looked at on disk (§6 M12's
    /// live reload, `app/watch.rs`).
    watch: watch::Watch,
    /// The last frame ran without the compositor asking for it, so the
    /// window is hidden. Nothing is polled on disk while it is.
    hidden: bool,
    /// The file being read again in place: its old picture stays up until
    /// the new one lands, and goes if the new bytes fail.
    reloading: Option<PathBuf>,
    /// The file on screen, missing from the folder's latest listing. It stays
    /// the current entry until it is left, and is taken out then.
    vanished: Option<PathBuf>,
    /// How many times the watcher reloaded the file on screen.
    #[cfg(test)]
    reloads: usize,
    /// A transport key pressed before the controller for the file existed: the
    /// command, whether it came from key repeat, the file it was meant for, and
    /// when. `open_temporal` replays it, and only for that same file and within
    /// [`PENDING_TRANSPORT_MAX_AGE`] — which is also what keeps a transport key
    /// pressed on a *still* from ever firing at a video opened later. Last press
    /// wins; there is only ever one key in flight here.
    pending_transport: Option<(Command, bool, PathBuf, Instant)>,
    /// One-shot latch so the window-map timestamp is logged exactly once.
    logged_first_frame: bool,

    /// A clipboard copy is on a thread and has not answered yet.
    ///
    /// The blocking encode used to be its own rate limit: a held `y` could only
    /// fire as fast as `wl-copy` finished. Off-thread it would fire as fast as
    /// key repeat, so this is that limit, kept — one copy at a time, and the
    /// last thing on the clipboard is the one the key was for.
    copying: bool,

    /// A file chooser that is up, waiting to be answered (`o`). The dialog is
    /// somebody else's window on somebody else's thread, so what the app holds
    /// is the channel it will answer on — and while it is held, a second `o`
    /// does nothing rather than opening a second picker.
    picker: Option<std::sync::mpsc::Receiver<fileops::Picked>>,

    /// Where the blank state's buttons landed last frame, when it is what is
    /// on screen — and their own hover/press fades, which cannot share the
    /// toolbar's because they are keyed by a different kind of control.
    blank_hits: Option<ui::blank::Hits>,
    blank_hovers: ui::hover::Hovers<ui::blank::BlankHit>,
    blank_press: Option<ui::blank::BlankHit>,

    /// The grade panel's own pointer, scroll, typing and place (`g`). It
    /// lives outside the edit session because where the panel sits is the
    /// user's, not the file's.
    grade_panel: ui::gradepanel::Panel,
    /// The panel's histogram, counted on a thread of its own.
    histogram: ui::histogram::Worker,
    /// **Clipping warnings** (`C`, or a click on the histogram): a way of
    /// looking, not an edit — it is on the app, not the document, nothing
    /// undoes it, and it carries on to the next picture.
    clipping: bool,
    /// The white-balance pipette is armed (`w`, or the color section's
    /// button): the next click on the picture reads a neutral there.
    picking_white: bool,
    /// The edit session's entry in the edit store, when it has one.
    stored: Option<StoreLink>,
    /// The edit store a test runs against (`App::edit_store`). `None` is no
    /// store at all, so no test reaches the real one.
    #[cfg(test)]
    store_at: Option<dlv_doc::store::Store>,
    /// The whole window this frame. `area`, which everything else is laid
    /// out in, is what the docked grade panel leaves of it.
    window: egui::Rect,
    /// The snapshot driver's device (`app/snapshot.rs`): a GPU with no
    /// window, so the grade preview runs when nothing is on screen.
    #[cfg(test)]
    headless: Option<snapshot::Gpu>,
}

impl App {
    /// `path` is `None` for a bare `delightviewer` — a window with no file in
    /// it, which is the blank state rather than an error (§the empty state).
    pub fn new(path: Option<PathBuf>, library: Library, launch: LaunchOptions) -> App {
        // One file, not the folder. The listing is a `read_dir` plus a
        // Unicode-fold sort of every name in it, and this runs *before the
        // window exists* — §4.1's whole subject. `Library::start` already asked
        // the scan worker for it; `Msg::Siblings` folds it in.
        let siblings = match &path {
            Some(p) => Siblings::single(p),
            None => Siblings::empty(),
        };
        let mut keymap = Keymap::default_bindings();
        if let Some(config) = Keymap::user_overrides_path() {
            if let Ok(text) = std::fs::read_to_string(&config) {
                for warning in keymap.apply_overrides(&text) {
                    log::warn!("{warning}");
                }
            }
        }
        App {
            siblings,
            library,
            gfx: None,
            placeholder: None,
            image: None,
            outgoing: None,
            neighbors: Vec::new(),
            ghosts: Vec::new(),
            promoted: None,
            pending_placeholder: None,
            pending_doc: None,
            pending_pages: Vec::new(),
            player: None,
            mpris: None,
            mpris_actions: Vec::new(),
            anim: None,
            vector: None,
            model: None,
            edit: None,
            edit_mode: false,
            launch_edit: launch.edit,
            launch_autoplay: launch.autoplay,
            video_swap_pending: false,
            screenshot: launch.screenshot,
            marks_on_disk: Vec::new(),
            graded: None,
            grade_preview: None,
            developing: None,
            pending_develop: None,
            after_develop: None,
            undevelopable: std::collections::HashSet::new(),
            saver: None,
            baker: None,
            pending_bake: None,
            saveas: None,
            print_dialog: None,
            sigpad: None,
            signatures: None,
            nav_confirm: None,
            quit_after_save: false,
            held_leave: None,
            pending_saves: Vec::new(),
            marks_failed: None,
            trashing: Vec::new(),
            trashed_at: Vec::new(),
            delete_confirm: None,
            preview_bake: None,
            press_started: None,
            bypass: false,
            key_mods: Mods::NONE,
            synth: None,
            hand: None,
            hand_last: None,
            scrub: None,
            transport_hits: None,
            scrub_overshoot: 0.0,
            scrub_spring: None,
            swapped_at: None,
            cover: None,
            error: None,
            gestures: Gestures::new(),
            keymap,
            pending_chords: Vec::new(),
            pending_chords_at: None,
            looping: false,
            last_export: None,
            info_open: launch.info,
            details_open: false,
            bg: Background::default(),
            transparency: None,
            pointer_pos: None,
            menu: None,
            secondary_travel: None,
            play_flash: None,
            swallow_press: false,
            help: ui::help::Help::default(),
            rename: None,
            hovers: ui::hover::Hovers::new(),
            bar_hot: None,
            ruler_hot: None,
            crop_aspect: None,
            loupe: ui::loupe::Loupe::default(),
            bar_press: None,
            duration_scrub: None,
            page_scrub: None,
            page_field: None,
            page_hot: false,
            field_hot: None,
            field_hovers: ui::hover::Hovers::new(),
            field_press: None,
            link_hot: None,
            link_hovers: ui::hover::Hovers::new(),
            link_press: None,
            field_entry: None,
            field_choices: None,
            synth_rest: None,
            restore_page: None,
            cursor: None,
            page_text: Default::default(),
            find: None,
            password: None,
            unlocking: None,
            toasts: ui::toast::Toasts::new(),
            meta: None,
            meta_reader: None,
            navigated_at: None,
            zoom_readout: None,
            zoom_shown_at: None,
            page_turned: None,
            page_turn_slides: false,
            page_above: None,
            page_below: None,
            page_jump: None,
            pixels_per_point: 1.0,
            debug: DebugScript::from_env(),
            quit: false,
            repaint_at: None,
            watch: watch::Watch::default(),
            hidden: false,
            reloading: None,
            vanished: None,
            #[cfg(test)]
            reloads: 0,
            pending_transport: None,
            logged_first_frame: false,
            copying: false,
            picker: None,
            blank_hits: None,
            blank_hovers: ui::hover::Hovers::new(),
            blank_press: None,
            grade_panel: ui::gradepanel::Panel::default(),
            histogram: ui::histogram::Worker::default(),
            clipping: false,
            picking_white: false,
            stored: None,
            #[cfg(test)]
            store_at: None,
            window: egui::Rect::NOTHING,
            #[cfg(test)]
            headless: None,
        }
    }

    /// The device, its queue and egui's renderer: the window's, or with no
    /// window the snapshot driver's.
    fn gpu(
        &mut self,
    ) -> Option<(
        &egui_wgpu::wgpu::Device,
        &egui_wgpu::wgpu::Queue,
        &mut egui_wgpu::Renderer,
    )> {
        #[cfg(test)]
        if self.gfx.is_none() {
            if let Some(g) = &mut self.headless {
                return Some((&g.device, &g.queue, &mut g.renderer));
            }
        }
        let gfx = self.gfx.as_mut()?;
        Some((&gfx.device, &gfx.queue, &mut gfx.renderer))
    }

    /// The framebuffer's size in physical pixels: the window's surface, or
    /// with no window the snapshot driver's frame.
    fn surface_size(&self) -> Option<(u32, u32)> {
        #[cfg(test)]
        if self.gfx.is_none() {
            return self.headless.as_ref().map(|g| (g.size[0], g.size[1]));
        }
        let gfx = self.gfx.as_ref()?;
        Some((gfx.surface_config.width, gfx.surface_config.height))
    }

    fn path(&self) -> PathBuf {
        self.siblings
            .current()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    /// Is there a file open at all? `false` is the blank state — a bare
    /// `delightviewer`, or the last file in a folder trashed out from under
    /// the viewer. Everything that would act on "the current file" has to ask.
    fn has_file(&self) -> bool {
        self.siblings.current().is_some()
    }

    /// The window title is the file name — that is what a quick look is
    /// about, and it is also what shows up before any pixels do.
    fn title(&self) -> String {
        let path = self.path();
        // A stream's name is its host, never its full URL — an RTSP URL
        // carries credentials, and the title bar is not where those go.
        if dv_media::is_stream_url(&path) {
            let s = path.to_string_lossy();
            let rest = s.split_once("://").map_or("", |x| x.1);
            let authority = rest.split('/').next().unwrap_or("");
            let host = authority.rsplit('@').next().unwrap_or(authority);
            return format!("Live — {host}");
        }
        path.file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "delightviewer".to_string())
    }

    /// The context stack, most specific first (§5). `Edit` goes in front of
    /// everything while edit mode is on, which is what makes `a`/`b`/`1`…
    /// tools and colors there and leaves them meaningless here. `Pdf` is
    /// pushed for **any** open vector document, not only a multi-page one: the
    /// page keys should mean the same thing (and say so in `?`) whether or not
    /// this particular PDF happens to have a second page. On a single-page
    /// document they are simply no-ops.
    fn contexts(&self) -> Vec<Context> {
        let mut out = Vec::with_capacity(5);
        if self.grade_shown() {
            out.push(Context::Grade);
        }
        if self.edit_mode {
            out.push(Context::Edit);
        }
        if self.vector.is_some() {
            out.push(Context::Pdf);
        }
        out.push(Context::View);
        out.push(Context::Global);
        out
    }

    fn init_gfx(&mut self, event_loop: &ActiveEventLoop) -> Result<(), crate::graphics::GfxError> {
        use winit::platform::wayland::WindowAttributesExtWayland;

        // Sized once, from the file the app starts on; nothing resizes it
        // later. Only a header is read, so this stays inside the cold-start
        // budget.
        let peek_started = Instant::now();
        let content = first_size::peek(&self.path());
        log::debug!(
            "t+{:>6.1}ms  first-size-peek  {content:?} in {:.3}ms",
            crate::since_start_ms(),
            peek_started.elapsed().as_secs_f64() * 1000.0
        );
        let (width, height) =
            first_size::window_size(content, first_size::monitor_size(event_loop));
        let attrs = Window::default_attributes()
            .with_title(self.title())
            .with_inner_size(winit::dpi::LogicalSize::new(width, height))
            .with_name(APP_ID, APP_ID);
        let window = Arc::new(
            event_loop
                .create_window(attrs)
                .map_err(|e| crate::graphics::GfxError(format!("create window: {e}")))?,
        );
        log::info!(
            "t+{:>6.1}ms  window-created  {}",
            crate::since_start_ms(),
            self.title()
        );
        self.gfx = Some(Gfx::new(window)?);
        Ok(())
    }

    /// Has the file chooser answered? `true` when something happened, which is
    /// what tells the event loop it has a frame to draw.
    fn poll_picker(&mut self) -> bool {
        let Some(rx) = &self.picker else { return false };
        let answer = match rx.try_recv() {
            Ok(a) => a,
            // Empty is the normal case — the dialog is still up. Disconnected
            // means the thread went away without answering, which is the same
            // thing as no picker at all.
            Err(std::sync::mpsc::TryRecvError::Empty) => return false,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                self.picker = None;
                return false;
            }
        };
        self.picker = None;
        match answer {
            fileops::Picked::File(path) => self.open_path(path, Instant::now()),
            // Closing the chooser is a decision, not a failure: nothing to say.
            fileops::Picked::Canceled => {}
            fileops::Picked::Failed(e) => self
                .toasts
                .notify(format!("Could not open a file: {e}"), true),
        }
        true
    }

    /// Drain everything the workers have produced. Textures cannot be built
    /// here (no egui context yet on the very first pass), so frames are
    /// parked and uploaded inside the redraw.
    fn poll_workers(&mut self) -> bool {
        let current = self.path();
        // Finished saves first: a toast about a file that landed should not
        // wait for the next decode.
        let saves: Vec<(u64, crate::export::Done)> = self
            .saver
            .as_mut()
            .map(crate::export::Saver::poll)
            .unwrap_or_default();
        let mut got = !saves.is_empty();
        for (seq, done) in saves {
            self.finish_save(seq, done);
        }
        // The preview bake, if one landed. Uploaded by the redraw this wakeup
        // is about to ask for — there is no `egui::Context` here.
        if let Some(done) = self
            .baker
            .as_mut()
            .and_then(crate::export::PreviewBaker::poll)
        {
            self.pending_bake = Some(done);
            got = true;
        }
        // The `i` bar's facts. Kept only for the file on screen: a read that
        // finished after two more arrow keys is about a file nobody is looking
        // at, and the bar it would fill is the *next* one's.
        if let Some(meta) = self.meta_reader.as_mut().and_then(MetaReader::poll) {
            if meta.path == current {
                self.meta = Some(meta);
                got = true;
            }
        }
        got |= self.poll_picker();
        // The grade panel's histogram.
        got |= self.histogram.poll();
        // The Print card's printers and their options, asked on a thread of
        // its own and rung in on the same doorbell.
        if let Some(d) = &mut self.print_dialog {
            got |= d.poll();
        }
        // Media keys and playerctl. Parked rather than run: `execute` wants the
        // frame's `Input`, and the frame is what this wakeup is asking for.
        if let Some(actions) = self.mpris.as_mut().map(crate::mpris::Mpris::poll) {
            got |= !actions.is_empty();
            self.mpris_actions.extend(actions);
        }
        let (messages, decoded) = self.library.poll();
        got |= decoded;
        for msg in messages {
            match msg {
                Msg::Placeholder(path, f) => {
                    if path == current && self.image.is_none() {
                        self.pending_placeholder = Some((path, f));
                    }
                }
                Msg::Loaded(path, doc) => {
                    // A try whose card was closed: dropped, nothing changes.
                    let canceled = self.unlocked(&path);
                    if path == current && !canceled {
                        // A protected PDF that opened: its card has done its
                        // job.
                        if self.password.as_ref().is_some_and(|c| c.path == path) {
                            self.password = None;
                        }
                        self.pending_doc = Some((path, doc));
                        self.error = None;
                    }
                }
                // The waveform is cached in the Library; the redraw picks it up
                // from there, so there is nothing to do but come back awake.
                Msg::Waveform(_, _) => {}
                // The sleeve is cached there too, and the upload that takes it
                // out has to happen inside a frame — so, again, the message's
                // whole job is to bring one.
                Msg::Cover(_, _) => {}
                Msg::Page(path, raster) => {
                    if path == current {
                        self.pending_pages.push((path, raster));
                    }
                }
                // Never reaches here — `Library::poll` parks these where
                // `take_ready` will find them. Named rather than wildcarded so
                // a variant added later cannot be swallowed by accident.
                Msg::Ready(_, _) => {}
                // Swallowed by `Library::poll` too: it only ends a scan.
                Msg::Unlisted => {}
                // The folder, listed off the event loop. Only adopted for the
                // file it was asked about: a scan that answers about somewhere
                // the viewer has since left would move the picture. A rescan
                // of the folder on screen (`app/watch.rs`) answers for
                // whichever of its files is current by then, and never
                // replaces a list that came with its own order.
                Msg::Siblings {
                    path,
                    files,
                    given,
                    mark,
                } => {
                    let here = self.siblings.current().map(Path::to_path_buf);
                    let asked = here.as_deref() == Some(path.as_path());
                    let same_folder = !given
                        && !self.siblings.is_given()
                        && here.as_deref().and_then(Path::parent) == path.parent();
                    // A list the app changed in hand since the scan was asked
                    // for (a rename, a trash, its undo, a save) may hold a
                    // file the answer does not, or the other way round. That
                    // answer is dropped and the folder listed again below. A
                    // folder that only changed on disk is adopted anyway, so
                    // a busy folder still gets a listing.
                    let fresh = given || mark == self.siblings.changes();
                    if (asked || same_folder) && fresh {
                        if given {
                            self.siblings.adopt_given(files);
                        } else {
                            // A file deleted under the viewer stays current
                            // until it is left (`after_file_change`).
                            self.vanished = here.filter(|p| !files.contains(p));
                            self.siblings.adopt(files);
                        }
                        // There are neighbors now — which is both something to
                        // warm and something for the n/total indicator and the
                        // info bar to say.
                        self.preload_neighbors();
                        if let Some(gfx) = &self.gfx {
                            gfx.window.set_title(&self.title());
                        }
                    }
                    // A dropped answer is asked again now. A folder that only
                    // changed on disk while it was listed waits for the next
                    // poll (`check_folder`), so one that fills faster than it
                    // lists is not listed back to back.
                    if (asked || same_folder) && !fresh && !self.siblings.is_given() {
                        if let Some(current) = self.siblings.current().map(Path::to_path_buf) {
                            if !self
                                .library
                                .listing_current(&current, self.siblings.changes())
                            {
                                self.library.scan(&current, self.siblings.changes());
                            }
                        }
                    }
                }
                Msg::Clipboard { result, quit } => {
                    self.copying = false;
                    // The screenshot session's Enter is copy-*and*-quit, and a
                    // failed copy must not be a closed window with nothing on
                    // the clipboard.
                    if quit && !result.is_error() {
                        if !self.hold_for_saves() {
                            self.quit = true;
                        }
                    } else {
                        self.toasts
                            .notify(result.message().to_string(), result.is_error());
                    }
                }
                // The undo offer went up before `gio` ran; this is the URI it
                // needs, or the news that there is nothing to undo.
                Msg::Trashed(path, Ok(uri)) => {
                    // The file is gone, and so are the edits set aside for it.
                    self.trashing.retain(|s| s.path != path);
                    self.toasts.bind_trash_uri(&path, uri);
                }
                Msg::Trashed(path, Err(e)) => {
                    // Also logged, not just toasted: `gio trash` refuses tmpfs
                    // and other "system internal" mounts, and a headless run
                    // has no toast to read.
                    log::warn!("trash {}: {e}", path.display());
                    self.toasts.drop_trash(&path);
                    // Back on screen with its edits (`after_file_change`) —
                    // unless going back would lose edits made since on the
                    // file now on screen. Then it is only put back in the
                    // list, and its edits wait for it there.
                    // What the store keeps is what is decided on.
                    self.store_write(None);
                    if self.edits_lost_by_leaving().is_some() {
                        self.siblings.add(&path);
                    } else {
                        self.put_back(&path);
                        self.after_file_change(None, Instant::now());
                    }
                    self.toasts.notify(format!("Trash failed: {e}"), true);
                }
                Msg::Untrashed(path, Ok(())) => {
                    self.put_back(&path);
                    self.after_file_change(None, Instant::now());
                    self.toasts.notify("Restored", false);
                }
                Msg::Untrashed(path, Err(e)) => {
                    log::warn!("restore {}: {e}", path.display());
                    self.toasts.notify(format!("Restore failed: {e}"), true);
                }
                // A neighbor that was warmed rather than decoded: classified,
                // given whatever cheap stand-in it had, and left alone (§6 M2's
                // preload policy, `state::warm_neighbor`).
                //
                // If it is what is *on screen*, the preload and the navigation
                // raced and the preload won: it was already inside a worker when
                // the request arrived, so the request could not change its lane
                // (`Decode::promote`). Ask again — this time nobody is guessing.
                // Unless the warm pass answered the question anyway, which is
                // what a video's probe now does: the doc is already cached, and
                // re-requesting it would only classify the file a third time.
                Msg::Deferred(path, kind) => {
                    if path == current && self.library.get(&path).is_none() {
                        log::debug!("re-requesting {kind:?} deferred under us");
                        self.library.request(&path);
                    } else {
                        log::debug!("warmed, not decoded: {kind:?} {}", path.display());
                    }
                }
                // A develop is wanted only by the file it was asked for, and
                // only while it is still on screen: one that lands after an
                // arrow key is a third of a second of work for a picture
                // nobody is looking at, and it goes. `after_file_change`
                // has already let go of `developing` by then.
                Msg::Developed(path, result) => {
                    if self.developing.as_ref() != Some(&path) || path != current {
                        log::debug!("develop for {} dropped", path.display());
                        continue;
                    }
                    self.developing = None;
                    match result {
                        Ok(developed) => self.pending_develop = Some((path, developed)),
                        Err(e) => {
                            self.undevelopable.insert(path.clone());
                            self.toasts.notify(undevelopable_reason(&path, &e), false);
                            self.edit_on_develop();
                        }
                    }
                }
                // A protected PDF without its password, or with a wrong one.
                // The log line names the file only: what was tried is never
                // written anywhere.
                Msg::Locked(path) => {
                    log::info!("{}: needs a password", path.display());
                    if let Some(view) = self.vector.as_mut().filter(|v| v.path == path) {
                        view.failed();
                    }
                    if path == current {
                        if self.reloading.as_ref() == Some(&path) {
                            self.drop_reloaded_picture();
                        }
                        self.error = Some(dlv_doc::DocError::Password.to_string());
                        self.locked(path);
                    } else {
                        self.try_answered(&path);
                    }
                }
                Msg::Text { path, page, layer } => {
                    self.text_arrived(&path, page, layer);
                }
                Msg::Found(found) => self.found(found),
                Msg::SearchDone { path, seq } => self.search_done(&path, seq),
                Msg::Failed(path, e) => {
                    log::warn!("{}: {e}", path.display());
                    // A password try that failed for another reason ends.
                    let canceled = self.unlock_failed(&path);
                    // A page render that failed is a render the view is still
                    // waiting for, and it waits for exactly one at a time: left
                    // set, it takes zoom and page navigation down with it for
                    // the rest of the document. The error is shown *and* the
                    // wait is ended, so the next gesture can ask again.
                    if let Some(view) = self.vector.as_mut().filter(|v| v.path == path) {
                        view.failed();
                    }
                    if path == current {
                        // New bytes that do not decode: the old picture goes,
                        // so the error view is what shows.
                        if self.reloading.as_ref() == Some(&path) {
                            self.drop_reloaded_picture();
                        }
                        if !canceled {
                            self.error = Some(e);
                        }
                    }
                }
            }
        }
        got
    }

    fn upload_pending(&mut self, ctx: &egui::Context) {
        // The one fact the decode workers cannot learn for themselves, told to
        // them as soon as there is a device to have asked (§item 3).
        self.library
            .set_max_texture_side(ctx.input(|i| i.max_texture_side).max(1) as u32);
        if let Some((_, f)) = self.pending_placeholder.take() {
            // A placeholder that arrives after the real image is worthless.
            if self.image.is_none() {
                // No worker copy for this one, on purpose: a yazi thumbnail is
                // a few hundred kilobytes, and keying its ready pixels by path
                // would collide with the real still's.
                self.placeholder = Some(upload(ctx, "placeholder", &f, None));
                log::info!("t+{:>6.1}ms  placeholder-drawn", crate::since_start_ms());
            }
        }
        self.upload_pending_pages();
        self.upload_pending_cover(ctx);
        self.upload_pending_develop(ctx);
        let Some((path, doc)) = self.pending_doc.take() else {
            return;
        };
        // A reload in place has landed: whatever was worked out from the old
        // pixels is asked again.
        if self.reloading.as_ref() == Some(&path) {
            self.reloading = None;
            self.transparency = None;
        }
        let temporal = matches!(doc, Doc::Temporal(_));
        match doc {
            Doc::Still(f) => {
                // Taken either way: a promoted neighbor's pixels are already
                // on the GPU, so the worker's copy of them is now dead weight.
                let ready = self.library.take_ready(&path);
                // A promoted neighbor is already these exact pixels on the
                // GPU; re-uploading them would only burn a frame's budget.
                if self.promoted.as_ref() != Some(&path) {
                    self.image = Some(upload(ctx, "image", &f, ready));
                }
                self.promoted = None;
                self.request_still_meta(&path, &f);
            }
            Doc::Animated(anim) => {
                self.request_meta(
                    &path,
                    Some(DocKind::AnimatedStill),
                    Some((anim.width, anim.height)),
                    None,
                );
                log::info!(
                    "t+{:>6.1}ms  animation  {} frames, {:.2}s loop",
                    crate::since_start_ms(),
                    anim.frames.len(),
                    anim.total_us() as f32 / 1e6
                );
                self.anim = Some(AnimState::new(anim));
            }
            Doc::Temporal(info) => {
                // The codecs come off the probe that opened the file, so the
                // info thread never opens it a second time to ask ffmpeg the
                // same question.
                self.request_meta(
                    &path,
                    Some(info.kind),
                    (info.width > 0)
                        .then(|| info.orientation.apply_to_size(info.width, info.height)),
                    info.codecs.clone(),
                );
                if !info.chapters.is_empty() {
                    log::info!(
                        "t+{:>6.1}ms  chapters  {}  {}",
                        crate::since_start_ms(),
                        info.chapters.len(),
                        info.chapters
                            .iter()
                            .enumerate()
                            .map(|(i, c)| format!(
                                "{}@{}",
                                crate::chapters::strip_title(&c.title, i + 1),
                                crate::ui::transport::timecode(c.start_us)
                            ))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                }
                let video = info.kind == DocKind::Video;
                self.open_temporal(&path, &info);
                // A clip's real frame is its first *video* frame, which the
                // player delivers on a later tick — the crossfade starts when
                // it lands (`tick_media`), not now, or the placeholder fades
                // out against nothing and the file name flashes through the
                // gap. Audio has no frame coming: its swap is the waveform
                // view, ready the moment the doc is, so it falls through.
                if video {
                    self.video_swap_pending = true;
                    self.apply_launch(true);
                    return;
                }
            }
            Doc::Model(scene) => {
                // A mesh reports its stats and a toolpath its layers (§6 M14).
                // Two `with_` calls rather than one because the two files have
                // genuinely different facts, and an `Option` per row would be a
                // panel that had to be asked what it was looking at.
                // The one kind read on this thread. A mesh or a toolpath has
                // no EXIF and no face to parse, so the read is a `stat` and a
                // head — next to the parse that has just finished, nothing —
                // and the facts that follow it are the app's own, which a
                // worker has no way to hand back.
                let meta = Meta::read(&path, Some(DocKind::Model), None);
                self.ensure_meta_reader();
                if let Some(reader) = &mut self.meta_reader {
                    reader.take_over(MetaAsk {
                        path: path.clone(),
                        kind: Some(DocKind::Model),
                        dimensions: None,
                        format: None,
                        profile: None,
                    });
                }
                self.meta = Some(match scene.as_ref() {
                    dlv_doc::Scene::Mesh(mesh) => {
                        let stats = mesh.stats();
                        log::info!(
                            "t+{:>6.1}ms  mesh  {} triangles, {:.1}x{:.1}x{:.1}mm, {}watertight  {}",
                            crate::since_start_ms(),
                            stats.triangles,
                            stats.size_mm[0],
                            stats.size_mm[1],
                            stats.size_mm[2],
                            if stats.watertight { "" } else { "not " },
                            path.display()
                        );
                        meta.with_model(stats)
                    }
                    dlv_doc::Scene::Path(toolpath) => {
                        log::info!(
                            "t+{:>6.1}ms  toolpath  {} extrusions, {} layers  {}",
                            crate::since_start_ms(),
                            toolpath.extrusions.len(),
                            toolpath.layer_count(),
                            path.display()
                        );
                        meta.with_gcode(toolpath)
                    }
                });
                let Some((width, height)) = self.surface_size() else {
                    return;
                };
                let Some((device, _, _)) = self.gpu() else {
                    return;
                };
                let aspect = width as f32 / height.max(1) as f32;
                let mut view = crate::mesh::ModelView::new(
                    device,
                    path.clone(),
                    scene,
                    aspect,
                    Instant::now(),
                );
                // A reload in place keeps the camera where it was. The old
                // view goes now; the new one renders on this same frame.
                if let Some(old) = self.model.as_ref().filter(|m| m.path == path) {
                    view.keep_camera(old);
                }
                self.close_model();
                self.model = Some(view);
                // The pixels arrive from `tick_model` on this same frame; the
                // crossfade starts when they do, not now.
                self.apply_launch(false);
                return;
            }
            Doc::Vector(info) => {
                let nominal = dlv_doc::vector::nominal_size(info.page_size(0));
                // **A specimen sheet has no dimensions to report** (§6 M13).
                // The sheet is a page this app composed, so 816 × 1056 is a
                // fact about the viewer and not about the file — and the bar
                // carries no labels to say which it meant. The font's own
                // numbers (glyphs, units per em) take the row instead.
                let size = (info.kind != DocKind::Font).then_some(nominal);
                self.request_meta(&path, Some(info.kind), size, None);
                log::info!(
                    "t+{:>6.1}ms  vector  {} page(s), {:.0}x{:.0}pt",
                    crate::since_start_ms(),
                    info.page_count(),
                    info.page_size(0).0,
                    info.page_size(0).1
                );
                let view = match self.vector.take() {
                    // A reload in place: same page, and the page on screen
                    // stays up until its new raster lands.
                    Some(mut view) if view.path == path => {
                        if let Some((_, _, renderer)) = self.gpu() {
                            view.reload((*info).clone(), renderer);
                        }
                        // Their ids went with the rest of the old pages.
                        self.page_above = None;
                        self.page_below = None;
                        // …and the text and the selection with the old bytes.
                        self.text_reloaded();
                        view
                    }
                    other => {
                        self.vector = other;
                        self.close_vector();
                        let mut view = VectorView::new(path.clone(), (*info).clone());
                        // An overwrite re-reads the file under the reader; it
                        // must not also send them back to page 1
                        // (`finish_save`).
                        if let Some(page) = self.restore_page.take() {
                            view.start_on(page);
                        }
                        view
                    }
                };
                self.vector = Some(view);
                // The pages themselves arrive as rasters; the crossfade starts
                // when the first one does, not now.
                self.apply_launch(false);
                return;
            }
        }
        self.swapped_at = Some(Instant::now());
        log::info!("t+{:>6.1}ms  real-frame-swapped", crate::since_start_ms());
        self.apply_launch(temporal);
    }

    /// A developed RAW, into the place of the camera's preview: the library's
    /// still, and the texture drawn from it, and then the edit mode `Tab`
    /// asked for.
    ///
    /// The texture is replaced in the same breath as the still, so view mode
    /// shows what edit mode will grade — the neutral develop — rather than a
    /// camera picture that no longer stands for the pixels behind it. The view
    /// transform is left alone: it is the same picture at the same size.
    fn upload_pending_develop(&mut self, ctx: &egui::Context) {
        let Some((path, developed)) = self.pending_develop.take() else {
            return;
        };
        if path != self.path() {
            self.after_develop = None;
            return;
        }
        self.toasts.clear_sticky_if(DEVELOPING);
        let crate::state::Developed { frame, ready } = developed;
        if !self.library.adopt_developed(&path, frame.clone()) {
            // The cache let go of the file between the answer and this frame,
            // so there is nothing to put it in place of — and nothing for
            // what the key asked for to open on.
            self.after_develop = None;
            return;
        }
        self.image = Some(upload(ctx, "image", &frame, ready));
        // The graded texture and the preview bake were made from the camera's
        // preview, if there were any; neither is this picture.
        self.close_grade();
        self.preview_bake = None;
        self.edit_on_develop();
    }

    /// Keep [`App::cover`] pointing at the sleeve of whatever is on screen.
    ///
    /// Driven off the Library rather than off a pending slot, which is what
    /// makes it self-correcting: arrowing away drops the texture, arrowing
    /// *back* to a song whose art is still cached puts it up again without
    /// another decode, and a file with no art can never be left holding the
    /// previous one's picture.
    ///
    /// Inside a frame because every upload in this app is (see
    /// [`App::upload_pending`]) — egui only knows the device's real maximum
    /// texture side once the frame's raw input is installed.
    fn upload_pending_cover(&mut self, ctx: &egui::Context) {
        let path = self.path();
        if self.cover.as_ref().is_some_and(|c| c.path == path) {
            return;
        }
        let Some(art) = self.library.cover(&path) else {
            // Either this file has no sleeve or it has not been decoded yet;
            // either way the slot is empty, not stale.
            self.cover = None;
            return;
        };
        // `dv_media::cover_art` was asked for at most `COVER_MAX_SIDE` on a
        // side, but the device has the last word — wgpu answers an oversized
        // texture with a validation panic rather than an error. Shrunk rather
        // than refused, exactly as `upload` does it: refusing would leave the
        // library holding art this frame is going to reconsider on the next
        // one, forever.
        let max = ctx.input(|i| i.max_texture_side).max(1) as u32;
        let shrunk = crate::state::fit_within(art.width, art.height, &art.rgba, max);
        let (size, pixels) = match &shrunk {
            Some(img) => ((img.width(), img.height()), img.as_raw().as_slice()),
            None => ((art.width, art.height), art.rgba.as_slice()),
        };
        let image =
            egui::ColorImage::from_rgba_unmultiplied([size.0 as usize, size.1 as usize], pixels);
        let handle = ctx.load_texture("cover", image, egui::TextureOptions::LINEAR);
        log::info!(
            "t+{:>6.1}ms  cover-drawn  {}×{}",
            crate::since_start_ms(),
            size.0,
            size.1
        );
        self.cover = Some(Cover {
            path,
            handle,
            size,
            shown_at: Instant::now(),
        });
    }

    /// Turn finished rasters into page textures (§4.4's atomic swap: the new
    /// texture is created, uploaded and registered before the outgoing one is
    /// freed, and the view only starts pointing at it on the next draw).
    fn upload_pending_pages(&mut self) {
        if self.pending_pages.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_pages);
        // Out of `self` while the device is borrowed, and put back after.
        let Some(mut view) = self.vector.take() else {
            return;
        };
        let mut first = false;
        let mut turned = None;
        if let Some((device, queue, renderer)) = self.gpu() {
            for (path, raster) in pending {
                if path != view.path {
                    continue;
                }
                let had = view.first_page_drawn;
                if let Some(direction) = view.accept(device, queue, renderer, &raster) {
                    turned = Some(direction);
                }
                first |= !had && view.first_page_drawn;
            }
        }
        self.vector = Some(view);
        if let Some(direction) = turned {
            self.page_turned = Some((direction, self.page_turn_slides));
        }
        if first {
            self.swapped_at = Some(Instant::now());
            log::info!("t+{:>6.1}ms  real-frame-swapped", crate::since_start_ms());
        }
    }

    /// Apply `--edit` / `--autoplay` to the first document that lands — the
    /// flags cannot act sooner, because a mode needs a document to enter it
    /// for. Consumed together whatever the document turned out to be: a
    /// launch flag spent on a picture is simply spent, which is what keeps
    /// `--autoplay` a fact about the *launch* and not about every video the
    /// arrow keys later reach.
    fn apply_launch(&mut self, temporal: bool) {
        let (edit, autoplay) = (self.launch_edit, self.launch_autoplay);
        if !edit && !autoplay {
            return;
        }
        self.launch_edit = false;
        self.launch_autoplay = false;
        if edit && !self.edit_mode {
            self.toggle_edit();
        }
        if autoplay && temporal {
            self.transport(Command::PlayPause, Instant::now(), false);
        }
    }

    /// Hand a video/audio file to the controller, building it on first use
    /// (§4.1 — cpal is not initialized until something actually plays).
    fn open_temporal(&mut self, path: &Path, info: &crate::state::TemporalInfo) {
        let now = Instant::now();
        let Some((device, queue, _)) = self.gpu() else {
            return;
        };
        let (device, queue) = (device.clone(), queue.clone());
        if self.player.is_none() {
            let player = Player::new(&device, &queue, now);
            // The snapshot driver has no window and nobody listening: its
            // runs are silent.
            #[cfg(test)]
            let player = match self.gfx.is_none() {
                true => player.silenced(),
                false => player,
            };
            self.player = Some(player);
        }
        let Some(player) = &mut self.player else {
            return;
        };
        player.open(path, info, now);
        // The desktop gets something to talk to on the same trigger and for the
        // same reason (§ MPRIS, `mpris.rs`): the first clip is the first moment
        // a media key could mean anything. Only with a window: an offscreen
        // run has no business on the session bus.
        if self.mpris.is_none() && self.gfx.is_some() {
            self.mpris = Some(crate::mpris::Mpris::start(self.library.waker_handle()));
        }
        // A transport key pressed while this file was still opening.
        if let Some((cmd, held, at)) = self.take_pending_transport(path, now) {
            self.transport(cmd, at, held);
        }
    }

    /// The deferred transport key, if it is still the right one to replay: same
    /// file, and recent enough that it is still the keypress the user is
    /// waiting on rather than one they have forgotten making.
    fn take_pending_transport(
        &mut self,
        path: &Path,
        now: Instant,
    ) -> Option<(Command, bool, Instant)> {
        let (cmd, held, for_path, at) = self.pending_transport.take()?;
        (for_path == path && now.duration_since(at) < PENDING_TRANSPORT_MAX_AGE)
            .then_some((cmd, held, at))
    }

    // ── Navigation ─────────────────────────────────────────────────────────

    /// Move `offset` files. Everything that changes the displayed file goes
    /// through here so the preload, the title and the view reset can never be
    /// forgotten. `animate` slides the strip — true for gestures; keyboard
    /// navigation switches instantly, exactly like the Carousel's arrow keys,
    /// so a held key flips through files as fast as they decode.
    fn navigate(&mut self, offset: i32, now: Instant, animate: bool) {
        // The launch flags describe the launch file; a launch file that never
        // decoded must not hand its `--edit` to whatever is navigated to.
        self.launch_edit = false;
        self.launch_autoplay = false;
        if self.siblings.len() <= 1 {
            return;
        }
        // Edits that are not on disk are worth a question (§6 M4).
        if self.guard_navigation(offset) {
            return;
        }
        let moved = match offset.cmp(&0) {
            std::cmp::Ordering::Greater => self.siblings.step(offset as isize).is_some(),
            std::cmp::Ordering::Less => self.siblings.step(offset as isize).is_some(),
            std::cmp::Ordering::Equal => false,
        };
        if !moved {
            return;
        }
        self.after_file_change(animate.then(|| offset.signum()), now);
    }

    /// PgUp/PgDn: `delta` files, **clamped to the ends of the folder** rather
    /// than wrapped.
    ///
    /// The arrows wrap, and should: one past the last file is the first, which
    /// is how you keep going round a folder. Ten past it is not — a jump that
    /// lands somewhere the eye cannot predict is a jump you have to undo, and
    /// in a folder of six files a wrapping ten would go nowhere at all.
    /// `PgUp`/`PgDn`: **one layer on a print, ten files anywhere else.**
    ///
    /// The key is the same and the unit is the file's — the rule the whole
    /// keymap already follows, and the same shape `[`/`]` take on a clip being
    /// cut. `direction` is ±1 of whichever unit this turns out to be.
    fn jump_or_layer(&mut self, direction: i32, now: Instant) {
        if self.print_transport().is_some() {
            let toast = self.print_transport_mut().map(|print| {
                let layer = print.step_layer(direction as i64, now);
                format!("Layer {} of {}", layer + 1, print.layer_count())
            });
            self.log_print(if direction < 0 {
                Command::JumpBack
            } else {
                Command::JumpForward
            });
            if let Some(text) = toast {
                self.toasts.notify(text, false);
            }
            return;
        }
        self.jump_files(direction * JUMP_STEP, now);
    }

    fn jump_files(&mut self, delta: i32, now: Instant) {
        let len = self.siblings.len();
        if len <= 1 {
            return;
        }
        let target = (self.siblings.index() as i32 + delta).clamp(0, len as i32 - 1);
        let step = target - self.siblings.index() as i32;
        if step != 0 {
            self.navigate(step, now, false);
        }
    }

    fn jump(&mut self, to_first: bool, now: Instant) {
        if self.guard_navigation(if to_first { i32::MIN } else { i32::MAX }) {
            return;
        }
        let moved = if to_first {
            self.siblings.first().is_some()
        } else {
            self.siblings.last().is_some()
        };
        if moved {
            // Home/End are keyboard: instant, like the arrows.
            self.after_file_change(None, now);
        }
    }

    /// Everything that must happen when the displayed file changes.
    fn after_file_change(&mut self, direction: Option<i32>, now: Instant) {
        // Logical points, not physical pixels: the slide's start offset is
        // added to handoffs measured in points, and mixing the two made the
        // incoming item start from the wrong place on a scaled display.
        let viewport_width = self
            .surface_size()
            .map(|(width, _)| width as f32)
            .unwrap_or(WINDOW_SIZE.0 as f32)
            / self.pixels_per_point.max(0.5);
        self.outgoing = self.image.take();
        self.placeholder = None;
        self.error = None;
        self.swapped_at = None;
        self.video_swap_pending = false;
        self.reloading = None;
        // A file deleted under the viewer leaves the list once it is left.
        if let Some(gone) = self.vanished.take() {
            if self.siblings.current() == Some(gone.as_path()) {
                self.vanished = Some(gone);
            } else if !gone.exists() {
                self.siblings.remove(&gone);
            }
        }
        self.meta = None;
        // The question the reader is holding was about the file we just left.
        if let Some(reader) = &mut self.meta_reader {
            reader.forget();
        }
        self.anim = None;
        self.pending_doc = None;
        // A develop is for the file it was asked about: it stops where it
        // is (the worker asks between stages), anything it still answers is
        // dropped when it lands, and its notice goes now. The next file's
        // develop, if it needs one, replaces it in the worker's one slot.
        self.pending_develop = None;
        self.after_develop = None;
        if self.developing.take().is_some() {
            self.library.cancel_develop();
            self.toasts.clear_sticky_if(DEVELOPING);
        }
        // Edits belong to a file, not to the viewer: moving on drops the
        // session (the confirm in `guard_navigation` is what makes sure that
        // is not a surprise), and the graded texture with it.
        //
        // Edit *mode* is not an edit, though, and it stays — so a folder can
        // be swiped through with the toolbar up, marking up the two frames
        // that need it without pressing Tab twice per file.
        // `ensure_edit_session` opens the next file's session when it lands.
        // Its kept edits are written first, whatever the throttle says.
        self.store_close();
        self.picking_white = false;
        self.edit = None;
        // A navigation held for a save was about the file being left.
        self.held_leave = None;
        // A file a failed trash brought back gets its edits back with it.
        let current = self.path();
        if let Some(i) = self.trashing.iter().position(|s| s.path == current) {
            self.edit = Some(self.trashing.remove(i));
        }
        self.preview_bake = None;
        self.saveas = None;
        // A print card is about the file it was opened on, like Save-as.
        self.print_dialog = None;
        // So is a password card: the arrows walk away from a locked file.
        self.password = None;
        // The form's questions belong to the document that asked them, so a
        // half-typed answer does not follow the viewer to the next file.
        self.field_entry = None;
        self.field_choices = None;
        self.field_press = None;
        // …and a press that went down on a link in the file being left is not
        // a click on whatever is under the pointer in the next one.
        self.link_press = None;
        self.close_grade();
        // Same reasoning as the player below: a page texture is freed here, so
        // a PDF cannot be the thing that slides away.
        self.close_vector();
        self.close_model();
        // Leaving a video must stop its audio, not merely stop drawing it. The
        // controller itself is kept — reopening one is a `set_source`.
        if let Some(mut player) = self.player.take() {
            if let Some((_, _, renderer)) = self.gpu() {
                player.close(renderer);
                // Closing frees the converted frame's texture, so a video
                // cannot be the thing that slides away: its pixels are
                // already gone.
                if self.outgoing.as_ref().is_some_and(|t| t._handle.is_none()) {
                    self.outgoing = None;
                }
            }
            self.player = Some(player);
        }
        self.navigated_at = Some(now);
        // The next file arrives at its own fit, which is a zoom nobody asked
        // for — and between two files of the same size the fit scale would not
        // even move to say so. The readout starts over, unspoken.
        self.zoom_readout = None;
        self.zoom_shown_at = None;
        self.gestures
            .reset_for_new_item(direction, now, viewport_width);

        let path = self.path();
        // The neighbor that was just on screen beside the drag *is* this
        // file: promoting its texture means the incoming slot is never empty
        // for even a frame while the real upload path catches up.
        if let Some(i) = self.neighbors.iter().position(|(p, _)| *p == path) {
            let (p, tex) = self.neighbors.swap_remove(i);
            self.image = Some(tex);
            self.swapped_at = Some(now);
            self.promoted = Some(p);
        } else {
            self.promoted = None;
        }
        // The file being shown is requested first, so the single worker's queue
        // is already a priority queue (state.rs). With no file at all there is
        // nothing to ask for, and asking anyway would classify the empty path
        // and paint its failure over the blank state.
        if self.has_file() {
            self.library.request(&path);
            if let Some(doc) = self.library.get(&path).cloned() {
                self.pending_doc = Some((path.clone(), doc));
            } else if let Some(e) = self.library.error(&path) {
                self.error = Some(e.to_string());
            }
            // Back on a protected PDF still waiting for its password.
            if self.library.is_locked(&path) {
                self.password = Some(ui::password::Card::new(path.clone()));
            }
            // **The stand-in for a file with no pixels yet.** A neighbor warmed
            // on the warm lane left a small picture of itself behind — yazi's
            // video thumbnail, a PDF's first page — and it goes in exactly where
            // the cold start's placeholder goes (§4.1): drawn immediately, and
            // crossfaded out when the real frame or the real page arrives.
            // Landing on a video is a picture now, not a file name.
            //
            // A decoded still needs none of this. Its pixels are already here,
            // and a blurry copy underneath them would be nothing but something
            // to fade out.
            let decoded = matches!(
                self.library.get(&path),
                Some(Doc::Still(_) | Doc::Animated(_))
            );
            if !decoded && self.image.is_none() {
                if let Some(f) = self.library.thumb(&path) {
                    self.pending_placeholder = Some((path.clone(), f));
                }
            }
            self.preload_neighbors();
        } else {
            self.image = None;
            self.outgoing = None;
            self.neighbors.clear();
        }

        if let Some(gfx) = &self.gfx {
            gfx.window.set_title(&self.title());
            gfx.request_redraw();
        }
    }

    /// The display size a file will occupy, from whatever the library already
    /// knows without decoding anything new — decoded pixels, a probe's
    /// dimensions, a page size. `None` when the shape is still unknown.
    fn doc_size(&self, path: &Path) -> Option<Vec2> {
        match self.library.get(path)? {
            Doc::Still(f) => {
                let (w, h) = f.display_size();
                Some(Vec2::new(w as f32, h as f32))
            }
            Doc::Animated(a) => Some(Vec2::new(a.width as f32, a.height as f32)),
            Doc::Temporal(info) if info.width > 0 && info.height > 0 => {
                let (w, h) = info.orientation.apply_to_size(info.width, info.height);
                Some(Vec2::new(w as f32, h as f32))
            }
            Doc::Temporal(_) => None,
            // A model has no shape until a camera is pointed at it, so a ghost
            // slab for one is the window's own shape.
            Doc::Model(_) => None,
            Doc::Vector(info) => {
                let (w, h) = dlv_doc::vector::nominal_size(info.page_size(0));
                Some(Vec2::new(w as f32, h as f32))
            }
        }
    }

    /// Turn the preloaded prev/next stills into textures, so they are already
    /// on the GPU when a drag reveals them. The current file always goes
    /// first, and a fresh navigation gets 250 ms of quiet before any
    /// neighbor work — a held arrow key must never pay for textures it flips
    /// straight past. A pointer going down waives the wait (a drag may be
    /// about to need them), and at most one neighbor uploads per frame so
    /// the warm-up can never hitch a live drag.
    fn upload_neighbors(&mut self, ctx: &egui::Context, input: &gesture::Input) {
        let keep: Vec<PathBuf> = [-1isize, 1]
            .iter()
            .filter_map(|&o| self.siblings.peek(o).map(Path::to_path_buf))
            .collect();
        self.neighbors.retain(|(p, _)| keep.iter().any(|k| k == p));
        // The stand-ins follow the same keep-set the library prunes its warm
        // artifacts with: a ghost for a file two away is a texture nothing can
        // reveal.
        self.ghosts.retain(|(p, _)| keep.iter().any(|k| k == p));
        let current_shown = self.image.is_some()
            || self.placeholder.is_some()
            || self.vector.is_some()
            || self.is_audio_view();
        if !current_shown || !keep.iter().any(|p| self.wants_neighbor_texture(p)) {
            return;
        }
        let settled = self
            .navigated_at
            .is_none_or(|at| input.now.duration_since(at) > Duration::from_millis(250));
        if !settled && !input.pointer_down {
            return;
        }
        for path in keep {
            if self.neighbors.iter().any(|(p, _)| *p == path) {
                continue;
            }
            if let Some(f) = self.library.still(&path).cloned() {
                let ready = self.library.take_ready(&path);
                self.neighbors
                    .push((path, upload(ctx, "neighbor", &f, ready)));
                break;
            }
            // An animated neighbor previews as its first frame — the real
            // loop starts when it becomes the current file.
            if let Some(a) = self
                .library
                .animation(&path)
                .filter(|a| !a.frames.is_empty())
                .cloned()
            {
                let image = egui::ColorImage::from_rgba_unmultiplied(
                    [a.width as usize, a.height as usize],
                    &a.frames[0].rgba,
                );
                let handle = ctx.load_texture("neighbor", image, egui::TextureOptions::LINEAR);
                self.neighbors.push((
                    path,
                    Texture {
                        id: handle.id(),
                        _handle: Some(handle),
                        size: (a.width, a.height),
                        orientation: Orientation::Normal,
                        user: Orientation::Normal,
                    },
                ));
                break;
            }
            if self.ghosts.iter().any(|(p, _)| *p == path) {
                continue;
            }
            // Not this file's pixels but its *picture*: the warm lane's
            // thumbnail or first page, which is the only thing the neighbor
            // slot can show for a file the decode pool deliberately never
            // warms (`state::warm_neighbor`).
            if let Some(f) = self.library.thumb(&path) {
                self.ghosts.push((path, upload(ctx, "ghost", &f, None)));
                break;
            }
        }
    }

    /// Is there GPU work left for `path`'s neighbor slot? The same order
    /// [`App::upload_neighbors`] takes: its own pixels first, a stand-in only
    /// when there are none — so a still that finishes decoding after its ghost
    /// went up still gets its real texture.
    fn wants_neighbor_texture(&self, path: &Path) -> bool {
        if self.neighbors.iter().any(|(p, _)| p == path) {
            return false;
        }
        if self.library.still(path).is_some() || self.library.animation(path).is_some() {
            return true;
        }
        !self.ghosts.iter().any(|(p, _)| p == path) && self.library.thumb(path).is_some()
    }

    /// Warm the two files on either side, and drop anything further away.
    ///
    /// `preload`, not `request`: a neighbor that turns out to be a video, an
    /// audio file or a PDF is never *decoded* here (§6 M2). Warming those would
    /// mean a decoder — and, for audio, a full waveform pass — running for a
    /// file nobody has asked to see, three of them at a time in a folder of
    /// clips. Stills stay eagerly warmed; that is what makes `→` instant.
    ///
    /// What the others get is the warm lane's cheap pass instead
    /// (`state::warm_neighbor`): a probe, a thumbnail, a first page. Nothing
    /// that plays, and nothing that survives past the `{0, ±1}` keep-set this
    /// prunes with.
    fn preload_neighbors(&mut self) {
        let keep: Vec<PathBuf> = [0isize, 1, -1]
            .iter()
            .filter_map(|&o| self.siblings.peek(o).map(Path::to_path_buf))
            .collect();
        for path in keep.iter().skip(1) {
            self.library.preload(path);
        }
        self.library.prune(&keep);
    }

    // ── Command router ─────────────────────────────────────────────────────

    fn execute(&mut self, cmd: Command, input: &gesture::Input, held: bool, mods: Mods) {
        self.key_mods = mods;
        // **Nothing that acts on "the current file" may run when there is not
        // one.** Most of the table is already inert on a blank window — there
        // is nothing to zoom, play or navigate — but the file operations are
        // not, and one of them is genuinely dangerous: `path()` answers the
        // empty path with no file open, and `gio trash ""` resolves that
        // against the working directory. A `d` on the blank state trashed the
        // **directory delightviewer was launched from**. `y` was the same bug
        // wearing a harmless coat (an empty path onto the clipboard) and `r`
        // opened a rename field over nothing.
        //
        // Swallowed here as one rule rather than guarded call by call, so a
        // command added later cannot forget to ask.
        if !self.has_file()
            && (is_export(cmd)
                || matches!(
                    cmd,
                    Command::CopyImage
                        | Command::CopyPath
                        | Command::Trash
                        | Command::Delete
                        | Command::Rename
                        | Command::RenameFresh
                        | Command::Save
                        | Command::SaveAs
                        | Command::SaveFrame
                        | Command::SaveFrameAs
                        | Command::SaveOverwrite
                        | Command::Print
                        | Command::ToggleEdit
                        | Command::ToolPan
                        | Command::ToolArrow
                        | Command::ToolBox
                        | Command::ToolEllipse
                        | Command::ToolHighlight
                        | Command::ToolPen
                        | Command::ToolText
                        | Command::ToolPixelate
                        | Command::ToolCrop
                        | Command::GradePanel
                        | Command::CopyLook
                        | Command::PasteLook
                        // Space on a blank window: there is nothing to play
                        // and nothing to show differently.
                        | Command::CycleDisplay
                ))
        {
            return;
        }
        // **A save does not need an edit to exist.** Every save path reads its
        // document out of the edit session, which used to mean `s` in preview
        // mode wrote nothing at all — and "the file was not edited" is not a
        // reason to refuse to write it. Re-encoding *is* a thing you do to an
        // untouched file: an avif of a 4 MB screenshot, a jpeg of a png, a
        // clip remuxed to mp4. So a save opens a session first if there is not
        // one, and an empty session bakes the identity — the same pixels,
        // through the same pipeline, into whatever format was asked for.
        if is_export(cmd)
            || matches!(
                cmd,
                Command::Save
                    | Command::SaveOverwrite
                    | Command::SaveFrame
                    | Command::SaveAs
                    | Command::SaveFrameAs
            )
        {
            self.ensure_save_session();
        }
        match cmd {
            Command::Quit => self.request_quit(),
            Command::Escape => self.escape(input),
            Command::Help => self.help.toggle(),

            Command::PrevSibling => self.navigate(-1, input.now, false),
            Command::NextSibling => self.navigate(1, input.now, false),
            Command::FirstSibling => self.jump(true, input.now),
            Command::LastSibling => self.jump(false, input.now),
            // Ten files, not one — and not animated: a slide transition of ten
            // files is a slide transition of the two on either end of a jump
            // nobody watched happen.
            // …and on a **print** they are one layer, which is the PDF's page
            // grammar on the other file in this application with a stack of
            // numbered things in it (`print_transport_key` says why).
            Command::JumpBack => self.jump_or_layer(-1, input.now),
            Command::JumpForward => self.jump_or_layer(1, input.now),

            // ── Edit mode (§4.5, §6 M4) ─────────────────────────────────────
            Command::ToolPan => self.set_tool(Tool::Pan),
            Command::ToolArrow => self.set_tool(Tool::Arrow),
            Command::ToolBox => self.set_tool(Tool::Box),
            Command::ToolEllipse => self.set_tool(Tool::Ellipse),
            Command::ToolHighlight => self.set_tool(Tool::Highlight),
            Command::ToolPen => self.set_tool(Tool::Pen),
            Command::ToolText => self.set_tool(Tool::Text),
            Command::ToolPixelate => self.set_tool(Tool::Pixelate),
            // Reaching for the signature tool with nothing adopted opens the
            // modal instead of arming an empty hand: the request is "sign
            // this", and the first answer to it is "with what?".
            Command::ToolSignature => self.arm_signature(),
            Command::AdoptSignature => self.open_signature_pad(),
            Command::ToolCrop => self.set_tool(Tool::Crop),
            // Like the tool keys, `g` is a door into edit mode and not only a
            // key you can press once you are already there: reaching for the
            // grade *is* the request to edit.
            Command::GradePanel => self.toggle_grade(),
            // The panel's own keys (`Context::Grade`, so only while it is
            // open). The compare is the key itself, held or tapped:
            // `route_keys` pressed it on the panel, and `tick_compare` lets
            // go when it comes up.
            Command::GradeCompare => {}
            Command::GradeSectionPrev
            | Command::GradeSectionNext
            | Command::GradeFirst
            | Command::GradeLast => {
                if let (true, Some(state)) = (self.grade_shown(), &mut self.edit) {
                    match cmd {
                        Command::GradeSectionPrev => self.grade_panel.focus_section(state, -1),
                        Command::GradeSectionNext => self.grade_panel.focus_section(state, 1),
                        Command::GradeFirst => self.grade_panel.focus_end(state, false),
                        _ => self.grade_panel.focus_end(state, true),
                    }
                }
            }
            Command::GradeType => {
                if let (true, Some(state)) = (self.grade_shown(), &self.edit) {
                    self.grade_panel.begin_typing(state);
                }
            }
            Command::GradeReset | Command::GradeResetRow => {
                if let (true, Some(state)) = (self.grade_shown(), &mut self.edit) {
                    let twice = cmd == Command::GradeReset;
                    if self.grade_panel.reset_key(state, twice, input.now) {
                        self.toasts.notify("Look reset".to_string(), false);
                    }
                }
            }
            // The arrows have four meanings in edit mode, in this order: the
            // crop rectangle, then the grade panel, then **the document's
            // pages**, then — with none of those on screen — the ones they
            // have everywhere else, so edit mode never takes away the way out
            // of a picture. Save-as is not in the list because it takes the
            // keyboard whole while it is up (`route_save_as`), the way the
            // help sheet does.
            //
            // The pages are in the list because marking up a document is
            // reading it: annotating page 3 means getting to page 3, and the
            // `Pdf` context's own `↑`/`↓` are shadowed here by an `Edit`
            // binding whose first two meanings a PDF mostly does not have (no
            // grade is offered on one at all). The crop still wins when the
            // crop tool is in hand — a tool deliberately picked up owns its
            // keys — and `PgUp`/`PgDn`, `Home`/`End` and the page number reach
            // the pages there.
            Command::GradePrev | Command::GradeNext => {
                let delta = if cmd == Command::GradePrev { -1 } else { 1 };
                if self.nudge_crop(
                    if delta < 0 {
                        crop::Edge::Top
                    } else {
                        crop::Edge::Bottom
                    },
                    mods,
                ) {
                } else if self.grade_shown() {
                    // The rows the panel shows, in its order, folds skipped.
                    if let Some(state) = &mut self.edit {
                        self.grade_panel.focus(state, delta);
                    }
                } else if self.vector.is_some() {
                    self.page_step(delta, input, false);
                } else {
                    // Nothing else wants the arrows: they are the volume, and
                    // in edit mode that is the clip's own gain.
                    self.volume_or_gain(delta < 0, input.now, held);
                }
            }
            Command::GradeLess | Command::GradeMore => {
                let steps = if cmd == Command::GradeLess { -1.0 } else { 1.0 };
                let detail = self.detail_range();
                if self.nudge_crop(
                    if steps < 0.0 {
                        crop::Edge::Left
                    } else {
                        crop::Edge::Right
                    },
                    mods,
                ) {
                } else if self.grade_shown() {
                    // The focused row's value, or on the mixer's chips the
                    // color.
                    if let Some(state) = &mut self.edit {
                        self.grade_panel.step(state, steps, detail);
                    }
                } else {
                    self.navigate(if steps < 0.0 { -1 } else { 1 }, input.now, false);
                }
            }
            // The modified arrows: only a crop command while the crop tool is
            // in hand, and otherwise whatever the chord meant before.
            Command::CropTop | Command::CropBottom | Command::CropLeft | Command::CropRight => {
                let edge = match cmd {
                    Command::CropTop => crop::Edge::Top,
                    Command::CropBottom => crop::Edge::Bottom,
                    Command::CropLeft => crop::Edge::Left,
                    _ => crop::Edge::Right,
                };
                let grading = self.grade_shown();
                let detail = self.detail_range();
                if !self.nudge_crop(edge, mods) {
                    match (edge, mods.shift, mods.alt, mods.ctrl) {
                        // With the grade panel up, the modified side arrows
                        // step the focused slider finer (`Shift`, a fifth of
                        // a step) or coarser (`Ctrl`, five) — delightvideo's
                        // panel keys.
                        (crop::Edge::Left | crop::Edge::Right, shift, false, ctrl)
                            if grading && shift != ctrl =>
                        {
                            let size = if shift { 0.2 } else { 5.0 };
                            let sign = if edge == crop::Edge::Left { -1.0 } else { 1.0 };
                            if let Some(state) = &mut self.edit {
                                self.grade_panel.step(state, sign * size, detail);
                            }
                        }
                        (crop::Edge::Top, true, false, false) => {
                            self.transport(Command::VolumeUp, input.now, held)
                        }
                        (crop::Edge::Bottom, true, false, false) => {
                            self.transport(Command::VolumeDown, input.now, held)
                        }
                        _ => {}
                    }
                }
            }
            // Rotate and flip (§6 M15). Each press composes onto whatever the
            // document already carries, which is what makes `r r` a half turn
            // without this knowing how far round it already is.
            // The straighten's keys: the value in hand — the angle or a
            // keystone, whichever the ruler's selector says — while the crop
            // tool is out on a still, and otherwise the frame steps (and,
            // shifted, the skips) they shadow — so a clip in edit mode still
            // steps.
            Command::StraightenLess | Command::StraightenMore => {
                let sign = if cmd == Command::StraightenLess {
                    -1.0
                } else {
                    1.0
                };
                if !self.nudge_straighten(sign, mods.shift) {
                    let fallback = match (cmd, mods.shift) {
                        (Command::StraightenLess, false) => Command::StepBack,
                        (Command::StraightenLess, true) => Command::SkipBack,
                        (_, false) => Command::StepForward,
                        (_, true) => Command::SkipForward,
                    };
                    self.transport(fallback, input.now, held);
                }
            }
            Command::Level => self.arm_level(),
            Command::StraightenAxis => self.cycle_axis(),
            Command::CropLock => self.toggle_crop_lock(),
            Command::RotateCw => self.reorient(Orientation::Rotate90),
            Command::RotateCcw => self.reorient(Orientation::Rotate270),
            Command::FlipHorizontal => self.reorient(Orientation::FlipH),
            Command::FlipVertical => self.reorient(Orientation::FlipV),
            // `0`: back to the file as it is on disk, in one undo step —
            // annotations, crop, grade, trim and cuts together, because a
            // "reset" that left one of them behind would be a trap.
            //
            // With nothing edited there is nothing to put back, and the key
            // means what the rest of the number row means: the view. That is
            // the whole of the old `0` reading, kept — `z` is the fit that is
            // *only* ever the fit (§the keymap's note on the pair).
            // With Save-as up, `0` resets the *settings* rather than the
            // edits — the same key meaning the same thing one level in.
            Command::ResetEdits if self.saveas.is_some() => self.save_as_reset(),
            // With the grade panel up `0` never gets here: the panel's own
            // `0` shadows it (`GradeReset`, the focused row, and twice the
            // look), because a `0` that wiped the crop and the annotations
            // from inside the panel would be a reset of the wrong size. What
            // still arrives — the menu's "Reset all edits" — means what it
            // says.
            // With the crop tool in hand `0` is the crop tool's: the
            // rectangle back to the frame, and twice the turn and keystones
            // too — a reset of the size of the tool in hand, as the grade
            // panel's is (`reset_crop`).
            Command::ResetEdits if self.cropping() => self.reset_crop(input.now),
            Command::ResetEdits => {
                if self.has_resettable_edits() {
                    self.reset_edits();
                } else {
                    self.gestures.command(Command::ZoomFit, input);
                }
            }
            Command::Redo => {
                if let Some(state) = &mut self.edit {
                    if !state.redo() {
                        self.toasts.notify("Nothing to redo", false);
                    }
                }
            }
            Command::WidthUp | Command::WidthDown => {
                let delta = if cmd == Command::WidthUp { 1 } else { -1 };
                if let Some(state) = &mut self.edit {
                    state.set_size(delta);
                }
            }
            Command::Confirm => self.confirm(),
            // Non-destructive markup's other half: what is picked up can be
            // put back down *or* thrown away. Silent with nothing selected —
            // the key means nothing rather than something surprising.
            Command::DeleteAnnot => {
                if let Some(state) = &mut self.edit {
                    state.delete_selected();
                }
            }
            Command::Color1
            | Command::Color2
            | Command::Color3
            | Command::Color4
            | Command::Color5
            | Command::Color6
            | Command::Color7
            | Command::Color8
            | Command::Color9 => {
                // The command's own name carries the swatch number, so the
                // keymap, the help sheet and the palette cannot disagree
                // about which key is which color.
                let index = cmd
                    .name()
                    .strip_prefix("color-")
                    .and_then(|n| n.parse::<usize>().ok())
                    .unwrap_or(1)
                    .saturating_sub(1);
                // **With the crop tool in hand the number row is a ratio**:
                // the digit opens the band's field with itself in it, so
                // `4`, `:`, `5`, Enter is a 4:5 crop. A color picked mid-crop
                // would color nothing — there is no mark to draw while the
                // crop is out — so nothing is lost by it.
                if self.cropping() {
                    self.open_crop_field(&(index + 1).to_string());
                } else if let Some(state) = &mut self.edit {
                    state.set_color(index);
                    // Reaching a color by its number is also how you find out
                    // the dropdown was not needed — so it goes away.
                    state.close_menus();
                }
            }
            Command::SetIn => self.set_mark(true),
            Command::SetOut => self.set_mark(false),
            Command::CutStart => self.cut_start(),
            Command::CutEnd => self.cut_end(),
            Command::Save => self.save_edits(Dest::Versioned, None),
            Command::SaveOverwrite => self.save_edits(Dest::Overwrite, None),
            Command::SaveFrame => self.save_frame(),
            Command::SaveAs => self.open_save_as(false),
            Command::SaveFrameAs => self.open_save_as(true),
            // **The `s` chords.** The eight formats are one arm because they
            // differ only in the name they hand `SaveAs::select` — which is
            // also the one thing that knows whether this document can be
            // written that way, so an inapplicable chord is refused in exactly
            // one place. Shift on the second letter opens the card on that
            // format instead of writing the file, which is `s`/`S` one level
            // in.
            Command::ExportPng
            | Command::ExportJpeg
            | Command::ExportAvif
            | Command::ExportGif
            | Command::ExportMp4
            | Command::ExportWeb
            | Command::ExportPdf
            | Command::ExportSvg => self.export_format(cmd, mods.shift),
            Command::ExportClipboard => self.export_clipboard(),
            // Nothing exported yet this session is not an error: `s .` on a
            // fresh window is `s s`, which is the save it would have repeated
            // if the session had one.
            Command::ExportRepeat => match self.last_export {
                Some(cmd) => self.export_format(cmd, false),
                None => self.save_edits(Dest::Versioned, None),
            },
            Command::ExportReveal => self.save_and_reveal(),

            Command::ZoomIn
            | Command::ZoomOut
            | Command::ZoomFit
            | Command::ZoomActual
            | Command::ZoomDouble
            | Command::ZoomTriple
            | Command::ZoomQuadruple => {
                // On a model the zoom keys are the camera's: `=`/`-` dolly and
                // `0` re-frames (§6 M11). `1`–`4` — the source-pixel multiples
                // — have nothing to be a percentage *of*, so they re-frame too
                // rather than doing nothing.
                if let Some(view) = &mut self.model {
                    if !view.is_frozen() {
                        match cmd {
                            Command::ZoomIn => view.orbit.dolly(-crate::mesh::KEY_DOLLY),
                            Command::ZoomOut => view.orbit.dolly(crate::mesh::KEY_DOLLY),
                            _ => view.orbit.reframe(),
                        }
                    }
                    return;
                }
                if self.gestures.command(cmd, input) {
                    self.show_zoom(input.now);
                }
            }

            Command::ToggleInfo => self.info_open = !self.info_open,
            Command::ToggleDetails => self.details_open = !self.details_open,
            Command::CycleDisplay => self.cycle_display(input, held),
            Command::SectionPlane | Command::FlipSection => {
                self.section_plane(cmd == Command::FlipSection)
            }
            Command::PickWhite => self.pick_white_key(),
            Command::ToggleClipping => self.toggle_clipping(),
            Command::CopyLook => {
                self.copy_look();
                // The panel's plain `Ctrl`+`c` is the look *and* what the
                // chord means everywhere else (`CopyQuit`, a screenshot
                // session's copy-and-go), so it takes nothing away.
                if mods.ctrl && !mods.shift {
                    self.copy_quit();
                }
            }
            Command::PasteLook => self.paste_look(),
            Command::Fullscreen => self.toggle_fullscreen(),

            Command::CopyImage => self.copy_image(),
            Command::CopyQuit => self.copy_quit(),
            Command::CopyText => self.copy_text(),
            Command::SelectAll => self.select_all(),
            Command::Find => self.open_find(),
            Command::OpenFile => self.open_picker(),
            Command::Print => self.open_print_dialog(),
            Command::CopyPath => self.copy_path(),
            // `d` means the trash and nothing else. It used to double as the
            // unsaved-edits discard while that question was up — and the
            // question expired faster than its own toast, so a `d` pressed on
            // the toast's word trashed the file instead. One key, one meaning.
            Command::Trash => self.trash(input.now),
            // Permanent, so it asks first: the first `D` arms a confirm toast,
            // the second one inside CONFIRM_LIFETIME (or the toast's button)
            // deletes. The staleness check matters — an armed confirm whose
            // toast has faded must count as a fresh first press, or a `D`
            // minutes later would delete on a question nobody can see.
            Command::Delete => {
                if self
                    .delete_confirm
                    .take()
                    .is_some_and(|asked| asked.elapsed() <= ui::toast::CONFIRM_LIFETIME)
                {
                    self.delete(input.now);
                } else {
                    self.ask_delete();
                }
            }
            // With Save-as up, `r` is about the name *this save* is going to
            // give a file, not about the one on disk — the dialog's own
            // keyboard says the same thing (`route_save_as`), and this is the
            // path a rebound key, the menu or a debug script takes.
            Command::Rename if self.saveas.is_some() => self.save_as_reset_name(),
            Command::RenameFresh if self.saveas.is_some() => {
                if let Some(d) = &mut self.saveas {
                    d.clear_name();
                }
            }
            Command::Rename => self.rename = Some(ui::rename::Rename::start(&self.path())),
            Command::RenameFresh => {
                self.rename = Some(ui::rename::Rename::start_fresh(&self.path()))
            }
            // One command, two meanings, decided by what is on screen: in edit
            // mode `u` steps the edit history back; in view mode it takes back
            // the file operation the toast is still offering to undo — and
            // with no such offer up, it steps the edit history, which preview
            // mode keeps just as visible as edit mode does.
            Command::Undo => {
                if self.edit_mode {
                    if let Some(state) = &mut self.edit {
                        if !state.undo() {
                            self.toasts.notify("Nothing to undo", false);
                        }
                    }
                } else if self.toasts.has_undo() {
                    self.undo();
                } else if let Some(state) = &mut self.edit {
                    if !state.undo() {
                        self.toasts.notify("Nothing to undo", false);
                    }
                }
            }

            Command::ToggleEdit => self.toggle_edit(),

            // Transport (§5) — inert unless a temporal file is open, which is
            // why every arm goes through `transport`.
            Command::PlayPause
            | Command::ShuttleReverse
            | Command::ShuttleForward
            | Command::SkipBack
            | Command::SkipForward
            | Command::PrevEdge
            | Command::NextEdge
            | Command::StepBack
            | Command::StepForward
            | Command::Mute => self.transport(cmd, input.now, held),
            // **The loop is the viewer's, not the controller's.** It is a
            // session switch like the mute beside it — nothing is written and
            // nothing is remembered — and it applies to whichever of the two
            // transports is on screen, so it does not go through either.
            Command::ToggleLoop => {
                self.looping = !self.looping;
                self.toasts.notify(
                    if self.looping { "Loop on" } else { "Loop off" }.to_string(),
                    false,
                );
            }
            Command::VolumeUp | Command::VolumeDown => {
                self.volume_or_gain(cmd == Command::VolumeUp, input.now, held)
            }

            Command::PageUp => self.page_step(-1, input, false),
            Command::PageDown => self.page_step(1, input, false),
            Command::PageFirst => {
                let to = self.vector.as_ref().map(|v| -(v.page as i32)).unwrap_or(0);
                self.page_step(to, input, false);
            }
            Command::PageLast => {
                let to = self
                    .vector
                    .as_ref()
                    .map(|v| v.page_count() as i32 - 1 - v.page as i32)
                    .unwrap_or(0);
                self.page_step(to, input, false);
            }
        }
    }

    /// §6 M14's section plane. A model only — on anything else the key says
    /// why, the same courtesy `b` pays an opaque picture.
    fn section_plane(&mut self, flip: bool) {
        let Some((device, _, _)) = self.gpu() else {
            return;
        };
        let device = device.clone();
        let Some(view) = &mut self.model else {
            self.toasts
                .notify("Only a 3D model can be cut open".to_string(), false);
            return;
        };
        let said = if flip {
            view.flip_section(&device)
        } else {
            view.cycle_section(&device)
        };
        let hint = view.has_section();
        self.toasts.notify(
            match hint {
                // The plane is under the hand the moment it exists, and a
                // control nobody is told about is a control nobody uses: the
                // toast is where that sentence goes.
                true => format!("{said} · Ctrl-drag to move it"),
                false => said,
            },
            false,
        );
    }

    // ── The grade panel's switches ─────────────────────────────────────────

    /// The detail pair's range on the still on screen
    /// (`dlv_doc::grade::detail_range`): below 0 on a developed RAW, from 0 on
    /// everything else.
    fn detail_range(&self) -> (f64, f64) {
        self.edit
            .as_ref()
            .and_then(|s| self.library.still(&s.path))
            .map_or(dlv_doc::grade::SRGB_DETAIL_RANGE, |f| {
                dlv_doc::grade::detail_range(f.source())
            })
    }

    /// What the panel is told about the picture this frame.
    fn grade_source(&self) -> ui::gradepanel::Source {
        let frame = self.edit.as_ref().and_then(|s| self.library.still(&s.path));
        ui::gradepanel::Source {
            raw: frame.and_then(|f| f.raw.clone()),
            detail: self.detail_range(),
            histogram: self.histogram.histogram(),
            clipping: self.clipping,
            picking: self.picking_white,
        }
    }

    /// Is the session on screen a still's? The histogram and the pipette are
    /// a still's alone.
    fn editing_still(&self) -> bool {
        self.edit
            .as_ref()
            .is_some_and(|s| s.media == crate::edit::Media::Still && s.path == self.path())
    }

    /// `C`, or a click on the histogram: the clipping warnings on or off.
    fn toggle_clipping(&mut self) {
        if !self.editing_still() {
            self.toasts
                .notify("Clipping warnings are a still's".to_string(), false);
            return;
        }
        self.clipping = !self.clipping;
    }

    /// `w` in edit mode: the pipette on a still, and on a model the section
    /// plane the key means in view mode — a model has no white balance, and
    /// its plane is the one thing edit mode must not take off that key.
    fn pick_white_key(&mut self) {
        if self.model.is_some() {
            self.section_plane(false);
            return;
        }
        self.arm_white_pick(!self.picking_white);
    }

    /// Arm or disarm the pipette. Arming it opens the panel, so the two
    /// sliders it is about to move are on screen when they move.
    fn arm_white_pick(&mut self, on: bool) {
        if !on {
            self.picking_white = false;
            return;
        }
        if !self.editing_still() {
            self.toasts
                .notify("White balance is read from a still".to_string(), false);
            return;
        }
        if !self.grade_shown() {
            self.open_grade();
        }
        self.picking_white = true;
        self.toasts.notify(
            "Click something that should be white or gray".to_string(),
            false,
        );
    }

    /// The pipette's click, at `p` in the picture's display grid: the patch
    /// round the source pixel under it made neutral, as one undo step. A
    /// patch with nothing neutral to read leaves the pipette armed, so the
    /// next click can try somewhere else.
    fn pick_white_at(&mut self, p: dlv_doc::edit::Point) {
        let Some(state) = &self.edit else { return };
        let Some(frame) = self.library.still(&state.path).cloned() else {
            return;
        };
        let orientation = frame.orientation.then(state.doc.orient);
        // The click is on the picture as it is shown — straightened — so it
        // goes back through the turn before it goes back through the
        // orientation.
        let (dw, dh) = orientation.apply_to_size(frame.width, frame.height);
        let p = dlv_doc::edit::Straighten::of(self.preview_geometry(), dw as f32, dh as f32)
            .to_display(p);
        let picked =
            display_to_source(p, frame.width, frame.height, orientation).and_then(|(x, y)| {
                dlv_doc::grade::pick_white_balance(
                    frame.source(),
                    frame.width,
                    frame.height,
                    x,
                    y,
                    4,
                )
            });
        let Some((temperature, tint)) = picked else {
            self.toasts
                .notify("Nothing neutral to read there".to_string(), false);
            return;
        };
        self.picking_white = false;
        let Some(state) = &mut self.edit else { return };
        let before = crate::edit::grade::Look::of(&state.doc);
        let mut next = before;
        next.grade.temperature = temperature as f64;
        next.grade.tint = tint as f64;
        if next != before {
            state.checkpoint();
            next.store(&mut state.doc);
        }
    }

    /// `Ctrl`+`Shift`+`c`: the look of the picture on screen — its grade and
    /// its finish, never its crop, its turn or its marks — into `look.json`,
    /// where every window and the next launch can paste it from. With no
    /// session, the look is the one the store keeps for this picture, or the
    /// neutral one: copying an untouched picture's look is how a look is
    /// taken off.
    fn copy_look(&mut self) {
        let path = self.path();
        let kind = self.edit_kind().or_else(|| self.view_kind());
        if !kind.is_some_and(|k| crate::edit::Media::from_kind(k).has_grade()) {
            self.toasts
                .notify("There is no look to copy here".to_string(), false);
            return;
        }
        let look = match self.edit.as_ref().filter(|s| s.path == path) {
            Some(state) => dlv_doc::store::StoredLook {
                grade: state.doc.grade,
                finish: state.doc.finish,
            },
            None => {
                let kept = (kind == Some(DocKind::Still))
                    .then(|| self.edit_store().and_then(|store| store.load(&path)))
                    .flatten()
                    .unwrap_or_default();
                dlv_doc::store::StoredLook {
                    grade: kept.grade,
                    finish: kept.finish,
                }
            }
        };
        match dlv_doc::store::save_look(&look) {
            Ok(()) => self.toasts.notify("Look copied".to_string(), false),
            Err(e) => self
                .toasts
                .notify(format!("Could not copy the look: {e}"), true),
        }
    }

    /// `Ctrl`+`Shift`+`v`: the copied look onto the picture on screen, as one
    /// undo step — the grade on anything that has one, and the finish only
    /// on a still, which is the only thing that has a finish. From view mode
    /// it opens edit mode first, through a RAW's develop when there is one.
    fn paste_look(&mut self) {
        let Some(look) = dlv_doc::store::load_look() else {
            self.toasts.notify("No look copied yet".to_string(), false);
            return;
        };
        let kind = self.edit_kind().or_else(|| self.view_kind());
        if let Some(kind) = kind {
            if !crate::edit::Media::from_kind(kind).has_grade() {
                self.toasts.notify(
                    "There is no grade here to paste a look onto".to_string(),
                    false,
                );
                return;
            }
        }
        if !self.edit_mode {
            self.toggle_edit();
            if !self.edit_mode {
                if self.developing.is_some() {
                    self.after_develop = Some(AfterDevelop::PasteLook);
                }
                return;
            }
        }
        if self.edit.is_none() && self.developing.is_some() {
            self.after_develop = Some(AfterDevelop::PasteLook);
            return;
        }
        let path = self.path();
        let Some(state) = self.edit.as_mut().filter(|s| s.path == path) else {
            return;
        };
        let before = crate::edit::grade::Look::of(&state.doc);
        let mut next = before;
        next.grade = look.grade;
        if state.media == crate::edit::Media::Still {
            next.finish = look.finish;
        }
        if next != before {
            state.checkpoint();
            next.store(&mut state.doc);
        }
        self.toasts.notify("Look pasted".to_string(), false);
    }

    // ── The edit store ─────────────────────────────────────────────────────

    /// Does `0` have edits to put back? Edits not yet on disk, or edits the
    /// store restored — which are not in the file either, though the session
    /// has not changed them.
    fn has_resettable_edits(&self) -> bool {
        let Some(state) = &self.edit else {
            return false;
        };
        state.is_dirty()
            || (!state.doc.is_clean()
                && self
                    .stored
                    .as_ref()
                    .is_some_and(|l| l.path == state.path && l.base.is_some()))
    }

    // ── Vector documents (§4.4) ────────────────────────────────────────────

    /// The viewport in *physical* pixels, which is what a raster is sized in.
    fn viewport_px(&self, input: &gesture::Input) -> Vec2 {
        Vec2::new(
            input.viewport.x * self.pixels_per_point,
            input.viewport.y * self.pixels_per_point,
        )
    }

    /// One frame of the re-render pipeline: start the page-turn slide a landed
    /// raster earned, run the debounce, and point the view at the current page.
    /// Draw the model, if there is one, and hand the result to the draw path
    /// as an ordinary picture.
    ///
    /// **It renders into `image`.** That one line is what makes a model cost
    /// nothing anywhere else: the slide transition, the crossfade, the
    /// letterbox, the annotation `Mapping`, the `DLV_DEBUG_SHOT` capture and
    /// the info bar all act on `image` and have never had to know what put it
    /// there. The camera does the framing, so the view transform it is drawn
    /// with is the identity — which is exactly what `View::FIT` at scale 1 is.
    fn tick_model(&mut self, input: &gesture::Input) {
        if self.model.is_none() {
            return;
        }
        // The print's clock, advanced on wall time (the review's third item).
        // It runs before the render so the reveal this frame draws is the one
        // this frame's clock says — a tick after the pass would be a frame
        // behind for the whole of a playback.
        let looping = self.looping;
        if let Some(print) = self.model.as_mut().and_then(|v| v.print.as_mut()) {
            print.tick(input.now, looping);
        }
        // Physical pixels, not points: what is being rendered is the real
        // framebuffer, and 1× of the export ladder is what the screen has.
        let Some((width, height)) = self.surface_size() else {
            return;
        };
        let aspect = width as f32 / height.max(1) as f32;
        let resized = self
            .model
            .as_ref()
            .is_some_and(|v| v.size != (width.max(1), height.max(1)));
        if resized {
            if let Some(view) = &mut self.model {
                view.refit(aspect);
            }
        }
        let first = self.swapped_at.is_none();
        // Out of `self` while the device is borrowed, and put back after.
        let Some(mut view) = self.model.take() else {
            return;
        };
        let tex = self.gpu().and_then(|(device, queue, renderer)| {
            view.render(device, queue, renderer, width, height)
        });
        self.model = Some(view);
        let Some(tex) = tex else {
            return;
        };
        self.image = Some(Texture {
            _handle: None,
            id: tex.id,
            size: (tex.width, tex.height),
            orientation: Orientation::Normal,
            user: Orientation::Normal,
        });
        if first {
            self.swapped_at = Some(input.now);
            log::info!("t+{:>6.1}ms  real-frame-swapped", crate::since_start_ms());
        }
    }

    /// One frame of a scripted **hand** drag (§8 `handdrag=`), written straight
    /// into the frame's `Input` so that every layer — the orbit camera, the
    /// scrubber, the card and the gesture machine — answers it exactly as it
    /// answers a hand. `drag=`'s pointer is the edit layer's own and never
    /// reaches any of them, which is why routing needed a second word.
    fn apply_hand_drag(&mut self, input: &mut gesture::Input, area: egui::Rect) {
        let Some((p, more)) = self.hand.as_mut().map(SynthDrag::step) else {
            return;
        };
        if !more {
            self.hand = None;
        }
        let Some(pos) = p.pos else { return };
        let prev = self.hand_last.unwrap_or(pos);
        self.hand_last = p.down.then_some(pos);
        input.pointer = Some(Vec2::new(pos.x - area.center().x, pos.y - area.center().y));
        input.pointer_down = p.down;
        input.pointer_pressed = p.pressed;
        input.pointer_released = p.released;
        input.pointer_delta = Vec2::new(pos.x - prev.x, pos.y - prev.y);
    }

    /// **The orbit camera's pointer** (§6 M11).
    ///
    /// **The left button belongs to the folder, not to the camera.** A folder
    /// of mixed media is walked by swiping, and a model that ate the plain drag
    /// was a hole in that strip — you could swipe onto it and not off it. So
    /// the camera takes the buttons a CAD tool takes and leaves the primary
    /// drag to the gesture machine, which is what restores the pan-x sibling
    /// handoff and the pan-y dismiss on a model:
    ///
    /// | Gesture                | Does                    |
    /// |------------------------|-------------------------|
    /// | left drag              | swipe siblings / dismiss|
    /// | `Shift` + left drag    | zoom (wheel-free dolly) |
    /// | middle drag            | orbit                   |
    /// | `Shift` + middle drag  | pan                     |
    /// | right drag             | pan                     |
    /// | `Shift` + right drag   | orbit                   |
    /// | wheel                  | zoom                    |
    /// | `Ctrl` + camera drag   | slide the section plane |
    ///
    /// `Shift` is the one rule: it swaps orbit and pan, so either button can do
    /// either job and neither has to be the one you remember.
    ///
    /// Returns true while it is holding the pointer.
    fn model_pointer(
        &mut self,
        area: egui::Rect,
        input: &gesture::Input,
        scripted: Option<crate::edit::Pointer>,
    ) -> bool {
        let viewport_height = area.height().max(1.0);
        // Cloned before the view is borrowed: sliding the section plane rebuilds
        // its outline, which is a buffer and therefore needs the device.
        let device = self.gpu().map(|(device, _, _)| device.clone());
        let Some(view) = &mut self.model else {
            return false;
        };
        // Edit mode has the camera frozen and the tools have the pointer: a
        // drag there draws, and the shot holds still under it.
        if view.is_frozen() {
            return false;
        }
        // The wheel dollies whether or not the button is down — it is the one
        // control that works while the hand is nowhere near the model.
        let mut dolly = 0.0;
        for (unit, delta, _ctrl) in &input.wheel {
            dolly += gesture::normalize_wheel(*delta, *unit).y;
        }
        if input.wheel.is_empty() && (input.zoom_delta - 1.0).abs() > 1e-3 {
            // egui's own pinch, normalized — the same fallback the gesture
            // machine takes, and only when there were no wheel events, since
            // egui synthesizes this *from* ctrl+wheel.
            dolly -= (input.zoom_delta - 1.0) * 200.0;
        }
        if dolly != 0.0 {
            view.orbit.dolly(dolly);
        }
        // A double-click re-frames, which is `0` with the hand instead of the
        // keyboard — the same pairing a picture's double-click-to-fit is.
        if input.pointer_double {
            view.orbit.reframe();
            return true;
        }
        // A scripted drag (§8) is absolute positions with no delta, so the
        // delta is made here. It is the same three phases a hand runs — press,
        // move, release — which is what makes a photographed orbit an orbit
        // and not a second code path pretending to be one.
        if let Some(p) = scripted {
            match (p.pressed, p.down, p.released) {
                (true, _, _) => view.drag_from = p.pos,
                (_, true, _) => {
                    if let (Some(from), Some(to)) = (view.drag_from, p.pos) {
                        if p.shift {
                            view.orbit
                                .pan_by(to.x - from.x, to.y - from.y, viewport_height);
                        } else {
                            view.orbit.orbit_by(to.x - from.x, to.y - from.y);
                        }
                        view.drag_from = Some(to);
                    }
                }
                _ => view.drag_from = None,
            }
            return true;
        }
        // Which button is driving the camera. The primary is deliberately not
        // one of them unless Shift is held: bare left-drag is the folder's.
        let camera = if input.middle_down {
            Some(Camera::Orbit.flipped(input.shift))
        } else if input.secondary_down {
            Some(Camera::Pan.flipped(input.shift))
        } else if input.pointer_down && input.shift {
            Some(Camera::Zoom)
        } else {
            None
        };
        let Some(camera) = camera else {
            return false;
        };
        let (dx, dy) = (input.pointer_delta.x, input.pointer_delta.y);
        if dx != 0.0 || dy != 0.0 {
            // **Ctrl slides the section plane** (§6 M14), on whichever button
            // is driving the camera. The toggle deliberately does *not* claim
            // the drag while it is up — a cut is a thing you look at from
            // several sides, so taking the orbit away for as long as the plane
            // exists would cost more than the modifier does.
            if let (true, Some(device)) = (input.ctrl && view.has_section(), device.as_ref()) {
                // Both axes of the drag, because the plane's normal points
                // somewhere on the screen and only the camera knows where
                // (`ModelView::drag_section`).
                view.drag_section(device, dx, dy, viewport_height);
            } else {
                match camera {
                    Camera::Orbit => view.orbit.orbit_by(dx, dy),
                    Camera::Pan => view.orbit.pan_by(dx, dy, viewport_height),
                    // Up is closer, which is the wheel's sign and the drag
                    // idiom every 3D tool shares. The rate is the wheel's, so a
                    // drag the height of the window travels about as far as a
                    // handful of notches.
                    Camera::Zoom => view.orbit.dolly(-dy * DRAG_DOLLY_RATE),
                }
            }
        }
        self.cursor = Some(match camera {
            Camera::Zoom => egui::CursorIcon::ResizeVertical,
            _ => egui::CursorIcon::Grabbing,
        });
        true
    }

    /// Put the open model away, freeing the texture the draw is holding — the
    /// same invalidation `close_vector` does, and the same trap avoided.
    fn close_model(&mut self) {
        let Some(mut view) = self.model.take() else {
            return;
        };
        if let Some((_, _, renderer)) = self.gpu() {
            view.close(renderer);
        }
        if self.image.as_ref().is_some_and(|t| t._handle.is_none()) {
            self.image = None;
        }
        if self.outgoing.as_ref().is_some_and(|t| t._handle.is_none()) {
            self.outgoing = None;
        }
    }

    /// Is a 3D model what the window is showing? The orbit camera owns the
    /// pointer while it is (§6 M11), so the gesture machine is not asked.
    fn is_model_view(&self) -> bool {
        self.model.is_some()
    }

    // ── Edit mode (§4.5) ───────────────────────────────────────────────────

    /// `Tab`. Edit mode targets **stills** (§6 M4); everything else says so
    /// and stays where it is.
    fn toggle_edit(&mut self) {
        if self.edit_mode {
            self.leave_edit();
            return;
        }
        let path = self.path();
        let reason = match self.library.get(&path) {
            Some(Doc::Still(_)) => None,
            // A live stream has no duration to trim and no file to save back
            // to — there is nothing an edit could attach to.
            Some(Doc::Temporal(_)) if dv_media::is_stream_url(&path) => {
                Some("A live stream is view-only")
            }
            // A clip and a sound file both have a *duration* to edit (§6 M5);
            // an audio file has only that, and the toolbar says so.
            Some(Doc::Temporal(_)) => None,
            // §6 M6: every still tool, on a picture that keeps moving.
            Some(Doc::Animated(_)) => None,
            // A PDF is annotated and cropped (§6 M7); an SVG is annotated and
            // cropped too (§6 M12), and saved by editing its own source — so
            // the one drawing that stays view-only is the **compressed** one,
            // which has no source to edit until somebody gunzips it.
            Some(Doc::Vector(info)) => match info.kind {
                // A PDF opened with a password is read and printed, not
                // changed: its edits would have to be saved into an
                // encrypted file this app cannot write.
                DocKind::Pdf if info.protected => Some(text::PROTECTED),
                DocKind::Pdf => None,
                DocKind::Svg if is_compressed_svg(&path) => {
                    Some(dlv_doc::svgsave::COMPRESSED_REFUSAL)
                }
                DocKind::Svg => None,
                // §6 M13: the sheet is composed, not authored — a mark on one
                // would belong to a picture the app made up, and the file it
                // came from has nowhere to put it.
                DocKind::Font => Some("Fonts are view-only"),
                _ => Some("Drawings cannot be edited"),
            },
            // §6 M11: every tool and the signature, in screen space over a
            // camera the mode freezes.
            Some(Doc::Model(_)) => None,
            None => Some("Nothing to edit yet"),
        };
        if let Some(reason) = reason {
            self.toasts.notify(reason.to_string(), false);
            return;
        }
        // A RAW is shown by the camera's own preview, and graded from its
        // sensor data: the develop happens here, off the event loop, and edit
        // mode opens when it lands (`upload_pending_develop`). A second `Tab`
        // while it runs is the same request, not a new one.
        if self.needs_develop(&path) {
            self.start_develop(&path);
            return;
        }
        self.enter_edit();
    }

    /// Edit mode on the file on screen, whose document has already been found
    /// editable — the second half of `Tab`.
    fn enter_edit(&mut self) {
        let path = self.path();
        // The session survives a trip out to view mode and back — §6 M4's
        // "keep the edits in memory for the session".
        let media = crate::edit::Media::from_kind(match self.library.get(&path) {
            Some(Doc::Animated(_)) => DocKind::AnimatedStill,
            Some(Doc::Temporal(info)) => info.kind,
            Some(Doc::Vector(info)) => info.kind,
            Some(Doc::Model(_)) => DocKind::Model,
            _ => DocKind::Still,
        });
        if !matches!(&self.edit, Some(state) if state.path == path) {
            self.edit = Some(EditState::new(&path, media));
        }
        // Kept edits come back with the mode (`link_store`), before whatever
        // opened it acts on the session — and only with the mode: view mode
        // shows the file.
        self.link_store();
        // The adopted signatures follow the session in, and are refreshed when
        // the list has grown — a session opened by a *save* (`ensure_save_
        // session`) never asked for them, and one adopted in another window is
        // still one this one should offer.
        let signatures = self.adopted().to_vec();
        if let Some(state) = &mut self.edit {
            if state.signatures.len() != signatures.len() {
                state.set_signatures(signatures);
            }
        }
        self.edit_mode = true;
        // **The camera stops** (§6 M11). What is being annotated is a shot,
        // and a mark in screen space over a model that is still turning would
        // be pointing at whatever swung under it.
        if let Some(view) = &mut self.model {
            view.set_frozen(true);
        }
        self.help.close();
    }

    /// Is `path` a RAW whose still is still the camera's preview, and one the
    /// develop has not already turned down? Edit mode never grades a RAW's
    /// preview while its sensor data could be had: the sliders mean something
    /// different on the two, and a session must pair with the picture its
    /// edits will be baked from.
    fn needs_develop(&self, path: &Path) -> bool {
        dlv_doc::raw::is_raw_extension(path)
            && !self.undevelopable.contains(path)
            && self.library.still(path).is_some_and(|f| f.raw.is_none())
    }

    /// Ask for `path` to be developed, unless it already is being.
    fn start_develop(&mut self, path: &Path) {
        if self.developing.as_deref() == Some(path) {
            return;
        }
        self.developing = Some(path.to_path_buf());
        self.library.develop(path);
        // A state, not an event: it is true until the answer lands, which
        // takes it down.
        self.toasts.notify_sticky(DEVELOPING, false);
    }

    /// A develop's answer has landed for the file on screen — the RAW in its
    /// place, or a refusal that leaves the preview — and edit mode can open.
    /// When the mode was already on (a swipe onto a RAW with the toolbar up),
    /// `ensure_edit_session` opens the session on the next frame by itself.
    ///
    /// Then whatever the key that asked for the develop wanted beyond the
    /// mode (`after_develop`): `g` was a request for the grade panel and `c`
    /// for the crop, and the develop is only the wait in between. Without
    /// this the first `g` on a RAW opened edit mode and nothing else, and it
    /// took a second `g` to get what the first one asked for. That needs a
    /// session to act on, so with the mode already on it is opened now
    /// rather than next frame.
    fn edit_on_develop(&mut self) {
        let after = self.after_develop.take();
        if !self.edit_mode {
            self.enter_edit();
        } else if after.is_some() {
            self.ensure_edit_session();
        }
        match after {
            Some(AfterDevelop::Grade) => self.open_grade(),
            Some(AfterDevelop::Tool(tool)) => self.set_tool(tool),
            Some(AfterDevelop::PasteLook) => self.paste_look(),
            None => {}
        }
    }

    /// Back to view mode. The document stays; the *live* things — a half-drawn
    /// annotation, a crop rectangle nobody applied, the graded texture — do
    /// not, because view mode shows the file, not a preview of an edit.
    fn leave_edit(&mut self) {
        let bounds = self.crop_bounds().unwrap_or_default();
        if let Some(state) = &mut self.edit {
            annotate::commit_text(state);
            state.drag = None;
            state.clear_selection();
            // A rectangle the crop tool was still holding is applied on the
            // way out, like it is when the tool changes — `Tab` is not a
            // cancel, `Esc` is (`EditState::cancel`).
            crop::apply(state, bounds);
            state.crop = None;
            state.grade_open = false;
            state.close_menus();
        }
        self.saveas = None;
        self.edit_mode = false;
        self.picking_white = false;
        // The session survives the trip out; its kept edits are written now
        // rather than when the throttle next allows.
        self.store_write(None);
        // A develop that has not landed is a wait for edit mode, and leaving
        // the mode ends the wait: the develop stops, anything it still
        // answers is dropped where it arrives, and whatever the key wanted
        // opened with it goes too.
        self.after_develop = None;
        if self.developing.take().is_some() {
            self.library.cancel_develop();
            self.toasts.clear_sticky_if(DEVELOPING);
        }
        // A freeze is an aid for lining an annotation up, not a property of
        // the picture: view mode always loops (§1).
        if let Some(anim) = &mut self.anim {
            if anim.frozen_at.is_some() {
                anim.toggle_freeze(Instant::now());
            }
        }
        // The camera is handed back where the freeze found it.
        if let Some(view) = &mut self.model {
            view.set_frozen(false);
        }
        self.close_grade();
    }

    /// Edit mode outlives the file it was turned on for (§the swipe-and-mark-up
    /// flow): a navigation drops the *session* and keeps the *mode*, and this
    /// opens the next session as soon as the next file has decoded far enough
    /// to say what it is.
    fn ensure_edit_session(&mut self) {
        if !self.edit_mode {
            return;
        }
        let path = self.path();
        if self.edit.as_ref().is_some_and(|s| s.path == path) {
            // A session brought back without its link (a trash that failed)
            // is tied to its entry again once its file is back.
            if self.stored.is_none() {
                self.link_store();
            }
            return;
        }
        // A RAW swiped onto with the mode on is developed first, as `Tab`
        // would have developed it, and its session waits for the picture it
        // will be baked from — the same wait as a file still decoding.
        if self.needs_develop(&path) {
            self.start_develop(&path);
            return;
        }
        let kind = match self.library.get(&path) {
            Some(Doc::Still(_)) => DocKind::Still,
            Some(Doc::Animated(_)) => DocKind::AnimatedStill,
            // Edit mode does not follow you into a live stream, for the
            // compressed drawing's reason: there is nothing it could hold.
            Some(Doc::Temporal(_)) if dv_media::is_stream_url(&path) => {
                self.leave_edit();
                self.toasts
                    .notify("A live stream is view-only".to_string(), false);
                return;
            }
            Some(Doc::Temporal(info)) => info.kind,
            // A PDF and an SVG both keep the mode; a **compressed** drawing
            // ends it, rather than letting edit mode follow you into a file
            // that cannot take a mark.
            Some(Doc::Vector(info)) if info.kind == DocKind::Pdf && info.protected => {
                self.leave_edit();
                self.toasts.notify(text::PROTECTED.to_string(), false);
                return;
            }
            Some(Doc::Vector(info)) if info.kind == DocKind::Pdf => DocKind::Pdf,
            Some(Doc::Vector(info)) if info.kind == DocKind::Svg && !is_compressed_svg(&path) => {
                DocKind::Svg
            }
            Some(Doc::Model(_)) => DocKind::Model,
            Some(Doc::Vector(_)) => {
                self.leave_edit();
                self.toasts
                    .notify(dlv_doc::svgsave::COMPRESSED_REFUSAL.to_string(), false);
                return;
            }
            // Still decoding: come back next frame. A file that failed to
            // decode at all has nothing to edit either.
            None => {
                if self.error.is_some() {
                    self.leave_edit();
                }
                return;
            }
        };
        self.edit = Some(EditState::new(&path, crate::edit::Media::from_kind(kind)));
        self.link_store();
    }

    /// Open a session on the current file purely so that a save has something
    /// to read, without entering edit mode or touching one that already exists.
    ///
    /// The difference from [`Self::ensure_edit_session`] is what it is *for*:
    /// that one follows edit mode from file to file, this one is what makes
    /// `s` mean something in preview mode. It is deliberately silent about
    /// documents that cannot be saved — a PDF has no save path, and `s` on one
    /// is a no-op rather than a complaint about a key that is simply not for
    /// this kind of file.
    fn ensure_save_session(&mut self) {
        let path = self.path();
        if self.edit.as_ref().is_some_and(|s| s.path == path) {
            return;
        }
        let kind = match self.library.get(&path) {
            Some(Doc::Still(_)) => DocKind::Still,
            Some(Doc::Animated(_)) => DocKind::AnimatedStill,
            // `s` on a live stream: nothing to save, silently — the PDF rule.
            Some(Doc::Temporal(_)) if dv_media::is_stream_url(&path) => return,
            Some(Doc::Temporal(info)) => info.kind,
            Some(Doc::Vector(info)) if info.kind == DocKind::Pdf => DocKind::Pdf,
            Some(Doc::Vector(info)) if info.kind == DocKind::Svg && !is_compressed_svg(&path) => {
                DocKind::Svg
            }
            Some(Doc::Model(_)) => DocKind::Model,
            Some(Doc::Vector(_)) | None => return,
        };
        self.edit = Some(EditState::new(&path, crate::edit::Media::from_kind(kind)));
    }

    fn set_tool(&mut self, tool: Tool) {
        // `c` with the crop tool already in hand is the way back out, as `g`
        // is for the grade panel: the crop is applied, like the band's ×.
        if tool == Tool::Crop
            && self.edit_mode
            && self.edit.as_ref().is_some_and(|s| s.crop.is_some())
        {
            self.close_crop();
            return;
        }
        // Reaching for a tool is itself a request to edit: `Tab` toggles edit
        // mode, but it is not the only way in, and having to press it before
        // `a` does anything is a step that never carries information. If the
        // document cannot be edited at all, `toggle_edit` says so and this
        // stops here.
        // Reaching for a tool puts the pipette down.
        self.picking_white = false;
        if !self.edit_mode {
            self.toggle_edit();
            if !self.edit_mode {
                // A RAW develops first, and the tool is picked up when it
                // lands (`edit_on_develop`).
                if self.developing.is_some() {
                    self.after_develop = Some(AfterDevelop::Tool(tool));
                }
                return;
            }
        }
        // Edit mode is on but its session is waiting for a develop (a swipe
        // onto a RAW with the toolbar up): the same wait, the same promise.
        if self.edit.is_none() && self.developing.is_some() {
            self.after_develop = Some(AfterDevelop::Tool(tool));
            return;
        }
        // A tool this document does not have is not a mis-press to complain
        // about, it is a key that means nothing here — the toolbar already
        // says which ones exist.
        if !self.edit.as_ref().is_some_and(|s| s.media.allows(tool)) {
            // …with two exceptions, which are the tools a document *has* on
            // every other kind of file. A key that silently does nothing reads
            // as broken, and each of the two is missing for a reason worth one
            // sentence (§6 M11's crop on a model, §6 M12's pixelate on a
            // drawing).
            let media = self.edit.as_ref().map(|s| s.media);
            let reason = match (tool, media) {
                (Tool::Crop, Some(crate::edit::Media::Model)) => {
                    Some("A model has no crop — the camera is the crop")
                }
                (Tool::Pixelate, Some(crate::edit::Media::Drawing)) => {
                    Some("A drawing cannot be redacted — the words would stay in the source")
                }
                // The signature is a *document's* tool. `n` is a key anybody
                // who has signed a PDF here will try again on the next file,
                // and silence would read as broken.
                (Tool::Signature, Some(_)) => Some("Signing is for documents — open a PDF to sign"),
                _ => None,
            };
            if let Some(reason) = reason {
                self.toasts.notify(reason.to_string(), false);
            }
            return;
        }
        // The rectangle in hand lives in the frame at the angle in hand; a
        // fresh one starts in the frame at the document's.
        let bounds = self.crop_bounds().unwrap_or_default();
        let start = self
            .frame_at(
                self.edit
                    .as_ref()
                    .map_or_else(Default::default, |s| s.doc.geometry()),
            )
            .unwrap_or_default();
        let lock = self.crop_aspect();
        let Some(state) = &mut self.edit else { return };
        // Switching tools commits whatever was being typed, rather than
        // silently dropping it.
        annotate::commit_text(state);
        state.drag = None;
        // Reaching for a drawing tool puts the selection down — the outline
        // belongs to the hand, and nothing else acts on it.
        if tool != Tool::Pan {
            state.clear_selection();
        }
        state.close_menus();
        // The shape slot remembers: picking the pen from the list — or with
        // `p` — is what makes the slot a pen until something else changes it.
        if tool.is_shape() {
            state.shape = tool;
        }
        // **A signature is ink.** Reaching for it with the palette still on the
        // default moves the color to black, because red is the right default
        // for an arrow on a screenshot and the wrong one for somebody's name on
        // a contract. A color picked on purpose is never overridden.
        if tool == Tool::Signature && !state.color_chosen {
            state.color = dlv_doc::edit::PALETTE
                .iter()
                .position(|(name, _)| *name == "black")
                .unwrap_or(0);
        }
        // The grade is a mode like any other, so reaching for a tool puts it
        // away. Drawing an arrow with the grade panel still up used to leave
        // two things claiming the arrow keys and no way to tell which had them.
        state.grade_open = false;
        if tool == Tool::Crop {
            let geometry = state.doc.geometry();
            state.crop = Some(
                crop::CropState::start(state.doc.crop, start, geometry)
                    .with_aspect(crop::Aspect::from_pair(lock.ratio), lock.locked),
            );
            state.tool = Tool::Crop;
            return;
        }
        // Leaving the crop tool **applies** what the rectangle says rather
        // than throwing it away: the crop is a rectangle on the document until
        // the file is written, so picking up the arrow to draw on the cropped
        // picture is not "cancel the crop", it is "show me the crop".
        crop::apply(state, bounds);
        state.crop = None;
        state.tool = tool;
    }

    /// `g`, from either mode.
    ///
    /// The grade is a **mode**, not a panel that floats over one: opening it
    /// puts whatever tool was in hand down, the same way picking up a tool
    /// closes it (`set_tool`). Two modes armed at once is two answers to what a
    /// drag means and two claimants for the arrow keys.
    fn toggle_grade(&mut self) {
        // **A document has no grade**, and `g` says so rather than doing
        // nothing: an absent control on the toolbar is a clear statement, but
        // a key that silently ignores you reads as broken. The toolbar and the
        // key therefore answer the same question in the two places somebody
        // asks it.
        // Asked of the *media* rather than of a named kind, which is what
        // made a second no-grade document kind (§6 M11's model) a one-line
        // change rather than a second `==` beside this one.
        let kind = self
            .edit_kind()
            .or_else(|| (!self.edit_mode).then(|| self.view_kind()).flatten());
        if let Some(kind) = kind {
            if !crate::edit::Media::from_kind(kind).has_grade() && kind != DocKind::Audio {
                self.toasts.notify(
                    match kind {
                        DocKind::Model => {
                            "A model has no grade — the shading is the viewer's".to_string()
                        }
                        _ => "A document has no grade — the ink is the file's".to_string(),
                    },
                    false,
                );
                return;
            }
        }
        if !self.edit_mode {
            self.toggle_edit();
            if !self.edit_mode {
                // A RAW develops first, and the panel opens when it lands
                // (`edit_on_develop`).
                if self.developing.is_some() {
                    self.after_develop = Some(AfterDevelop::Grade);
                }
                return;
            }
            // Arriving here from view mode, the panel is what was asked for —
            // opening edit mode and then closing the panel would be one press
            // doing two opposite things.
            self.open_grade();
            return;
        }
        if self.edit.as_ref().is_some_and(|s| s.grade_open) {
            if let Some(state) = &mut self.edit {
                state.grade_open = false;
            }
            return;
        }
        self.open_grade();
    }

    /// Is the grade panel on screen? Open, and with room for it in the
    /// window: a window too small for the panel shows none, and then no key
    /// may drive a slider nobody can see (`layout::Layout::shown`).
    fn grade_shown(&self) -> bool {
        self.edit_mode
            && self.edit.as_ref().is_some_and(|s| s.grade_open)
            && self.grade_panel.shown(self.window)
    }

    /// Is the edit toolbar up? Not while the grade panel is open or the crop
    /// tool is in hand: each is a mode with its own controls, and the strip's
    /// tools are not what the hand is on there. The panel's `×` (or `g`, or
    /// `Esc`) and the crop's own way out bring it back.
    fn editbar_shown(&self) -> bool {
        self.edit_mode
            && !self.grade_shown()
            && self.edit.as_ref().is_some_and(|s| s.tool != Tool::Crop)
    }

    /// The egui context, for measuring text outside a frame's `Ui`: the
    /// window's, or with no window the snapshot driver's.
    fn egui_ctx(&self) -> Option<egui::Context> {
        #[cfg(test)]
        if self.gfx.is_none() {
            return self.headless.as_ref().map(|g| g.ctx.clone());
        }
        self.gfx.as_ref().map(|g| g.egui_ctx.clone())
    }

    /// The grade panel's share of the pointer (`gradepanel::Panel::pointer`).
    /// True when it took it, and then nothing under it may see it.
    fn grade_panel_pointer(
        &mut self,
        ctx: &egui::Context,
        input: &gesture::Input,
        area: egui::Rect,
    ) -> bool {
        if !self.grade_shown() {
            return false;
        }
        // A region being dragged out on the picture is the loupe's until it
        // is let go, over a floating panel as much as anywhere: the release
        // is what zooms (`loupe_pointer`).
        if self.loupe.select.is_some() {
            self.grade_panel.yield_pointer(input.pointer_down);
            return false;
        }
        let source = self.grade_source();
        self.grade_panel.set_source(source);
        // Alt is not in the gesture input — nothing under the panel reads
        // it — and the wheel is egui's smoothed delta, which a touchpad's
        // scroll comes through as it is.
        let (alt, scroll, time) = ctx.input(|i| (i.modifiers.alt, i.smooth_scroll_delta.y, i.time));
        let pointer = ui::gradepanel::Pointer {
            pos: input.pointer.map(|p| area.center() + egui::vec2(p.x, p.y)),
            down: input.pointer_down,
            pressed: input.pointer_pressed,
            double: input.pointer_double,
            shift: input.shift,
            alt,
            scroll,
            time,
        };
        let window = self.window;
        let Some(state) = &mut self.edit else {
            return false;
        };
        let cursor = self.grade_panel.pointer(window, state, &pointer);
        // A move or a resize writes the layout once, when it is let go.
        if !input.pointer_down {
            self.grade_panel.save_if_dirty();
        }
        // What a click on the panel asked of the app.
        let asked = self.grade_panel.take_requests();
        if asked.clipping {
            self.toggle_clipping();
        }
        if asked.pick {
            self.arm_white_pick(!self.picking_white);
        }
        // The header's `×`: what `g` does with the panel open.
        if asked.close {
            self.toggle_grade();
        }
        match cursor {
            Some(c) => {
                self.cursor = Some(c);
                true
            }
            None => false,
        }
    }

    /// Open the grade panel and disarm every other mode.
    fn open_grade(&mut self) {
        // In edit mode with the session still waiting on a develop, the
        // panel opens when the develop lands.
        if self.edit.is_none() && self.developing.is_some() {
            self.after_develop = Some(AfterDevelop::Grade);
            return;
        }
        self.grade_panel.load();
        let bounds = self.crop_bounds().unwrap_or_default();
        let Some(state) = &mut self.edit else { return };
        annotate::commit_text(state);
        state.drag = None;
        state.close_menus();
        // A crop rectangle still in hand is applied rather than dropped — the
        // same thing switching tools does, for the same reason.
        crop::apply(state, bounds);
        state.crop = None;
        state.tool = Tool::Pan;
        state.grade_open = true;
    }

    /// One arrow-key crop step. Returns false when the crop tool is not in
    /// hand, which is what lets the same chords keep their old meanings.
    fn nudge_crop(&mut self, edge: crop::Edge, mods: Mods) -> bool {
        if !self.edit_mode {
            return false;
        }
        let bounds = self.crop_bounds().unwrap_or_default();
        let Some(state) = self.edit.as_mut().filter(|s| s.crop.is_some()) else {
            return false;
        };
        let step = crop::nudge_step(mods.shift, mods.ctrl);
        // Alt grows the edge back out — delightvideo's frame-mode rule.
        let delta = if mods.alt { -step } else { step };
        if let Some(c) = &mut state.crop {
            c.rect = match c.ratio() {
                Some(ratio) => crop::nudge_locked(c.rect, edge, delta, bounds, ratio),
                None => crop::nudge(c.rect, edge, delta, bounds),
            };
        }
        true
    }

    /// The crop's aspect lock as the user left it, read the first time it is
    /// asked for.
    fn crop_aspect(&mut self) -> crate::layout::CropAspect {
        *self
            .crop_aspect
            .get_or_insert_with(crate::layout::CropAspect::load)
    }

    /// The lock in hand has changed: remember it, here and in `layout.json`,
    /// so the next crop — in this window or the next launch — starts with it.
    fn remember_crop_aspect(&mut self) {
        let Some(c) = self.edit.as_ref().and_then(|s| s.crop.as_ref()) else {
            return;
        };
        let next = crate::layout::CropAspect {
            locked: c.locked,
            ratio: c.aspect.to_pair(),
        };
        if self.crop_aspect != Some(next) {
            self.crop_aspect = Some(next);
            next.save();
        }
    }

    /// Is the crop tool in hand, in edit mode?
    fn cropping(&self) -> bool {
        self.edit_mode && self.edit.as_ref().is_some_and(|s| s.crop.is_some())
    }

    /// `X`, and the lock button: the aspect lock on or off.
    fn toggle_crop_lock(&mut self) {
        let Some(c) = self
            .edit
            .as_mut()
            .filter(|_| self.edit_mode)
            .and_then(|s| s.crop.as_mut())
        else {
            self.toasts.notify(
                "The aspect lock is the crop tool's — c picks it up".to_string(),
                false,
            );
            return;
        };
        c.close_aspect_ui();
        c.toggle_lock();
        self.remember_crop_aspect();
    }

    /// A ratio from the menu, or typed: lock to it and refit the crop.
    fn pick_crop_aspect(&mut self, aspect: crop::Aspect) {
        let Some(c) = self.edit.as_mut().and_then(|s| s.crop.as_mut()) else {
            return;
        };
        c.set_aspect(aspect);
        self.remember_crop_aspect();
    }

    /// The ratio field, open with `text` in it — a digit pressed with the crop
    /// tool in hand, or the menu's "Custom…" with nothing.
    fn open_crop_field(&mut self, text: &str) {
        if let Some(c) = self.edit.as_mut().and_then(|s| s.crop.as_mut()) {
            c.menu = false;
            c.field = Some(text.to_string());
        }
    }

    /// The ratio field's keyboard, which it takes whole while it is open, as
    /// every field here does: digits and the separators type, `Backspace`
    /// takes one back, `Enter` lands it and locks, `Esc` leaves the lock as
    /// it was. A ratio that does not parse says so and stays open to fix.
    fn route_crop_field(&mut self, ctx: &egui::Context) {
        let events = ctx.input(|i| i.events.clone());
        for event in events {
            let Some(c) = self.edit.as_mut().and_then(|s| s.crop.as_mut()) else {
                return;
            };
            let Some(field) = c.field.as_mut() else {
                return;
            };
            match event {
                egui::Event::Text(text) => {
                    for ch in text.chars() {
                        if (ch.is_ascii_digit() || ":xX/×. ".contains(ch))
                            && field.chars().count() < 12
                        {
                            field.push(ch);
                        }
                    }
                }
                egui::Event::Key {
                    key, pressed: true, ..
                } => match key {
                    egui::Key::Backspace => {
                        field.pop();
                    }
                    egui::Key::Enter => {
                        let text = field.clone();
                        match crop::Aspect::parse(&text) {
                            Some(aspect) => self.pick_crop_aspect(aspect),
                            None => self.toasts.notify(
                                format!("“{}” is not a ratio — try 4:5, 16x9 or 1.25", text.trim()),
                                false,
                            ),
                        }
                        return;
                    }
                    egui::Key::Escape => {
                        c.field = None;
                        return;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    /// The band's ×: put the crop tool down with the crop applied — what
    /// `Enter` does, and what picking up any other tool does.
    fn close_crop(&mut self) {
        let Some(bounds) = self.crop_bounds() else {
            return;
        };
        let Some(state) = &mut self.edit else { return };
        if state.crop.is_none() {
            return;
        }
        crop::apply(state, bounds);
        state.crop = None;
        // Back to the document's own first tool — a clip has no arrow.
        state.tool = state
            .media
            .toolbar(state.shape)
            .first()
            .copied()
            .unwrap_or(Tool::Pan);
    }

    /// `,` / `.`: move the value in hand — the angle, or a keystone — a step
    /// toward `sign`, ten with `coarse`. False when the crop tool is not in
    /// hand on a still, so the keys can step frames.
    fn nudge_straighten(&mut self, sign: f64, coarse: bool) -> bool {
        if !self.edit_mode {
            return false;
        }
        let full = self.edit_bounds().unwrap_or_default();
        let time = self.egui_time();
        let Some(state) = &mut self.edit else {
            return false;
        };
        straighten::nudge(state, sign, coarse, full, time)
    }

    /// egui's clock, which the crop band's motion runs on — zero before
    /// there is a context.
    fn egui_time(&self) -> f64 {
        self.egui_ctx()
            .map(|c| c.input(|i| i.time))
            .unwrap_or_default()
    }

    /// `/`: on to the next of the turn and the two keystones — picking the
    /// crop tool up first, as the level's key does, so the first press from
    /// anywhere lands on the vertical keystone.
    fn cycle_axis(&mut self) {
        let media = self.edit.as_ref().map(|s| s.media).or_else(|| {
            (!self.edit_mode)
                .then(|| self.view_kind())
                .flatten()
                .map(crate::edit::Media::from_kind)
        });
        if media.is_some_and(|m| !m.has_straighten()) {
            self.toasts
                .notify("Only a still straightens".to_string(), false);
            return;
        }
        let holding = self.edit_mode
            && self
                .edit
                .as_ref()
                .is_some_and(|s| s.tool == Tool::Crop && s.crop.is_some());
        if !holding {
            self.set_tool(Tool::Crop);
        }
        if let Some(state) = &mut self.edit {
            straighten::cycle_axis(state);
        }
    }

    /// The guided upright's window closing with no second line: the level
    /// goes down on its own, on time, whether or not the pointer moves.
    fn tick_level(&mut self, ctx: &egui::Context) {
        let time = ctx.input(|i| i.time);
        let Some(state) = &mut self.edit else { return };
        straighten::expire_guide(state, time);
        if let Some(at) = straighten::guide_deadline(state) {
            ctx.request_repaint_after(Duration::from_secs_f64((at - time).max(0.0) + 0.01));
        }
    }

    /// `\`, and the level button: arm the level — picking the crop tool up
    /// first, since the level is one of its controls — or put it down again.
    fn arm_level(&mut self) {
        let media = self.edit.as_ref().map(|s| s.media).or_else(|| {
            (!self.edit_mode)
                .then(|| self.view_kind())
                .flatten()
                .map(crate::edit::Media::from_kind)
        });
        if media.is_some_and(|m| !m.has_straighten()) {
            // A key that silently does nothing reads as broken.
            self.toasts
                .notify("Only a still straightens".to_string(), false);
            return;
        }
        let holding = self.edit_mode
            && self
                .edit
                .as_ref()
                .is_some_and(|s| s.tool == Tool::Crop && s.crop.is_some());
        if !holding {
            self.set_tool(Tool::Crop);
        }
        let Some(crop) = self.edit.as_mut().and_then(|s| s.crop.as_mut()) else {
            return;
        };
        crop.ruler = None;
        crop.level = match (holding, crop.level) {
            (true, Some(_)) => None,
            _ => Some(straighten::Level::default()),
        };
    }

    /// `0` with the crop tool in hand (`CropState::reset`): the rectangle
    /// back to the frame, and a second `0` straight after the turn and both
    /// keystones back to zero too. In hand like any other change in the
    /// tool — applied when it is put down, dropped by `Esc` — and nothing
    /// outside the tool (the look, the orientation, the marks) is touched.
    fn reset_crop(&mut self, now: Instant) {
        let Some(full) = self.edit_bounds() else {
            return;
        };
        let Some(crop) = self.edit.as_mut().and_then(|s| s.crop.as_mut()) else {
            return;
        };
        let both = crop.reset(full, now);
        self.toasts.notify(
            match both {
                true => "Crop and straighten reset",
                false => "Crop reset",
            },
            false,
        );
    }

    /// `0` in edit mode — throw every edit away, in one undoable step.
    fn reset_edits(&mut self) {
        let bounds = self.edit_bounds();
        let Some(state) = &mut self.edit else { return };
        // A live crop rectangle nobody applied goes too, and the crop tool is
        // handed a fresh full-picture rectangle rather than being put away:
        // `0` resets the edits, it does not change which tool is in hand.
        let cropping = state.crop.is_some();
        if state.doc == dlv_doc::edit::EditDoc::default() && !cropping {
            self.toasts.notify("Nothing to reset", false);
            return;
        }
        state.checkpoint();
        state.doc = dlv_doc::edit::EditDoc::default();
        state.text = None;
        state.drag = None;
        state.clear_selection();
        state.pending_cut = None;
        if let Some(old) = state.crop.take() {
            // The reset document is level, so the frame is the whole grid.
            // The lock is the user's and not an edit, so it stays as it was.
            state.crop = Some(
                crop::CropState::start(None, bounds.unwrap_or_default(), 0.0)
                    .with_aspect(old.aspect, old.locked),
            );
        }
        self.rest_grade();
        self.toasts.notify("Edits reset", false);
    }

    /// `r` / `R` / `H` / `V`, and the crop slot's dropdown: turn or flip the
    /// picture by `delta` (§6 M15).
    ///
    /// **One undo step per press, and the marks come with it.** The document
    /// carries the composed orientation and rewrites its own annots and crop
    /// into the new grid (`EditDoc::reorient`), so this only has to hand it the
    /// grid they are in *now* — which is `edit_bounds`, before anything moves.
    ///
    /// The live crop rectangle is restarted from the applied crop rather than
    /// remapped: it is a rectangle being dragged, its handles are in screen
    /// space, and the honest answer to "the picture turned under your drag" is
    /// the same rectangle over the same pixels with the handles where the eye
    /// now expects them.
    fn reorient(&mut self, delta: Orientation) {
        let Some(media) = self.edit.as_ref().map(|s| s.media) else {
            return;
        };
        // A key that silently does nothing reads as broken, and each `no` here
        // has a reason worth one sentence (`Media::has_orient`).
        if !media.has_orient() {
            self.toasts.notify(
                match media {
                    crate::edit::Media::Document | crate::edit::Media::Drawing => {
                        "A document's rotation is the document's — this edit layer does not turn one"
                    }
                    crate::edit::Media::Model => "Turn a model with the orbit, not with the picture",
                    _ => "Nothing to turn",
                }
                .to_string(),
                false,
            );
            return;
        }
        let Some(bounds) = self.edit_bounds() else {
            return;
        };
        let Some(state) = &mut self.edit else { return };
        state.close_menus();
        state.checkpoint();
        state.doc.reorient(delta, bounds.width(), bounds.height());
        // A half-typed text field is anchored in the old grid, and a drag in
        // progress is measured against a picture that just moved.
        state.text = None;
        state.drag = None;
        state.clear_selection();
        let lock = state.crop.as_ref().map(|c| (c.aspect, c.locked, c.axis));
        let applied = state.doc.crop;
        let geometry = state.doc.geometry();
        if let Some((aspect, locked, axis)) = lock {
            let bounds = self.frame_at(geometry).unwrap_or_default();
            if let Some(state) = &mut self.edit {
                // The lock comes along; `Original` follows the turn by itself,
                // since it is the frame's aspect and the frame just turned.
                // So does the ruler's selection.
                let mut fresh =
                    crop::CropState::start(applied, bounds, geometry).with_aspect(aspect, locked);
                fresh.axis = axis;
                state.crop = Some(fresh);
            }
        }
        // Nothing to say to the gesture layer: its scale is a multiple of the
        // *fit*, and the fit is recomputed every frame from the content size —
        // which `Texture::display_size` has already turned. A fitted picture
        // stays fitted through a quarter turn, and a zoomed one stays at the
        // zoom it was at, which is the answer either way.
    }

    /// `Enter`: run the Save-as dialog, apply the crop, or commit the text
    /// field.
    ///
    /// A live dialog answers its own Enter through `route_save_as`, which is
    /// where the name field's keys come from — but a `DLV_DEBUG_CMDS` script
    /// dispatches commands straight past the keyboard (§8), so this is the
    /// path a scripted `confirm` takes and both have to end in the same save.
    fn confirm(&mut self) {
        // The signature card is the outermost thing that can be waiting for an
        // answer, and its answer is the one verb it has.
        if self.sigpad.is_some() {
            self.adopt_signature();
            return;
        }
        if self.saveas.is_some() {
            self.commit_save_as();
            return;
        }
        if self.print_dialog.is_some() {
            self.send_to_printer();
            return;
        }
        // A form field is the innermost thing that can be waiting for an
        // answer, and it lives in view mode where none of the rest of this
        // function applies (§6 M8).
        if self.field_entry.is_some() {
            self.close_field(true);
            return;
        }
        // A multi-select list box is answered a row at a time, so Enter is the
        // key that says the set is finished — the same thing it says about a
        // line of typed text (§6 M8).
        if self.field_choices.is_some() {
            self.close_choices(true);
            return;
        }
        // The page number is the other view-mode field, and Enter means the
        // same thing in it: land the number. The widget's own Enter goes
        // through `draw_page_field`; this is the path a rebound key and a
        // `DLV_DEBUG_CMDS` `confirm` take, and both have to end in the jump.
        if self.page_field.is_some() {
            self.page_jump = self.close_page_field(true);
            return;
        }
        let Some(bounds) = self.crop_bounds() else {
            return;
        };
        let Some(state) = &mut self.edit else { return };
        if state.text.is_some() {
            annotate::commit_text(state);
            return;
        }
        if state.crop.is_some() {
            crop::apply(state, bounds);
            // Back to the document's own first tool — a clip has no arrow.
            state.tool = state
                .media
                .toolbar(state.shape)
                .first()
                .copied()
                .unwrap_or(Tool::Pan);
            return;
        }
        // Nothing was waiting for an answer. In a screenshot session Enter
        // still means accept — even from edit mode, satty's own grammar —
        // and `copy_quit` is inert everywhere else.
        self.copy_quit();
    }

    /// The rotation and flips the **edit** is asking for (§6 M15), or `Normal`
    /// when there is no session — or while a hold is peeling the edits off, in
    /// which case the picture on screen is the file and this is one of the
    /// things being peeled.
    fn user_orient(&self) -> Orientation {
        match self.showing_edits() {
            true => self.edit.as_ref().map(|s| s.doc.orient).unwrap_or_default(),
            false => Orientation::Normal,
        }
    }

    /// Restate the edit's rotation onto every **live** texture, once a frame.
    ///
    /// Once a frame rather than at the keystroke because it cannot then drift:
    /// a video frame and an animation frame are new textures several times a
    /// second, and a rotation applied only where a texture is *made* would be
    /// nine places to remember. The one texture skipped is the preview bake's,
    /// whose pixels are already turned — `edits_are_baked` is the same question
    /// the crop window and the annotation overlay ask of it, and the same
    /// answer keeps this from turning them twice.
    fn sync_user_orientation(&mut self) {
        let baked = self.edits_are_baked();
        let user = self.user_orient();
        let live = match baked {
            true => Orientation::Normal,
            false => user,
        };
        for tex in [self.image.as_mut(), self.graded.as_mut()]
            .into_iter()
            .flatten()
        {
            tex.user = live;
        }
        // yazi's thumbnail is never baked — it is the *file*, standing in until
        // the real pixels land — so it turns whatever the bake did.
        if let Some(tex) = self.placeholder.as_mut() {
            tex.user = user;
        }
    }

    /// The picture's full extent in display-oriented source pixels — the
    /// coordinate space every annotation and the crop live in.
    ///
    /// **Including the edit's own rotation** (§6 M15): the marks are in the grid
    /// that is on screen, so a quarter turn swaps this and every mark was
    /// carried across with it (`EditDoc::reorient`). It is asked of the document
    /// rather than of `user_orient` because the coordinate space is a fact about
    /// the document, not about what is being drawn this frame.
    fn edit_bounds(&self) -> Option<dlv_doc::edit::Rect> {
        let state = self.edit.as_ref()?;
        let user = state.doc.orient;
        let path = &state.path;
        let turned = |w: u32, h: u32| {
            let (w, h) = user.apply_to_size(w, h);
            Some(dlv_doc::edit::Rect::from_size(w as f32, h as f32))
        };
        if let Some(frame) = self.library.still(path) {
            let (w, h) = frame.display_size();
            return turned(w, h);
        }
        // An animation is decoded upright by `animated.rs`, so its display grid
        // and its source grid differ only by whatever the *edit* has turned it
        // — same as a clip's.
        if let Some(anim) = self.library.animation(path) {
            return turned(anim.width, anim.height);
        }
        // **A page is measured in points**, and that is the space its marks
        // and its crop are stored in (§6 M7): a PDF has no pixels of its own,
        // so the only resolution-independent thing to put an arrow on is the
        // page itself. The raster on screen is a rendering of it at whatever
        // density the zoom asked for, and the two are related by nothing the
        // annotation layer has to know about — `Mapping` fits the same aspect
        // either way.
        //
        // **A drawing is measured in its own viewBox** (§6 M12), which is the
        // space its author writes in and therefore the space a mark has to be
        // stored in for `svgsave` to put it into the file with no transform.
        // It is the same idea one step further: the resolution-independent
        // thing to put an arrow on is whatever the document calls a coordinate.
        if let Some(view) = self.vector.as_ref().filter(|v| v.path == *path) {
            if let Some(box_) = view.info.view_box {
                return Some(box_);
            }
            let (w, h) = view.info.page_size(view.page);
            return Some(dlv_doc::edit::Rect::from_size(w, h));
        }
        // **A model's marks live on the frame that was rendered** (§6 M11).
        // There is no source picture to anchor them to — the picture *is* the
        // camera's output — so the space is the view's own pixel grid, which
        // is also the 1× of the export ladder. A 2× export renders the same
        // camera twice as big and scales the marks by two (`EditDoc::scaled`).
        if let Some(view) = self.model.as_ref().filter(|v| v.path == *path) {
            return Some(dlv_doc::edit::Rect::from_size(
                view.size.0 as f32,
                view.size.1 as f32,
            ));
        }
        // A video frame's EXIF is the container's display matrix, and its
        // display grid is its source grid through that turn and then the edit's
        // (§6 M15) — the same composition `Plan::orient` carries on the export
        // side, and why the crop rectangle there is taken back through the
        // turn rather than used raw.
        match self.library.get(path) {
            Some(Doc::Temporal(info)) if info.has_video && info.width > 0 => {
                let (w, h) = info.orientation.apply_to_size(info.width, info.height);
                turned(w, h)
            }
            _ => None,
        }
    }

    /// The straightened frame of the picture at `geometry` (an angle alone
    /// will do) — the part of the grid the corrected picture covers
    /// everywhere — or the whole grid when level and unkeystoned. See
    /// `dlv_doc::edit::Straighten`.
    fn frame_at(
        &self,
        geometry: impl Into<dlv_doc::edit::Geometry>,
    ) -> Option<dlv_doc::edit::Rect> {
        Some(straighten::frame(self.edit_bounds()?, geometry))
    }

    /// What the crop rectangle lives inside: the corrected picture's outline
    /// at the geometry in hand — the crop tool's live one while it is out,
    /// the document's otherwise — with the frame a crop starts as.
    fn crop_bounds(&self) -> Option<crop::Bounds> {
        let state = self.edit.as_ref()?;
        Some(crop::Bounds::of(
            self.edit_bounds()?,
            geometry_in_hand(state),
        ))
    }

    /// Is the crop tool showing the whole corrected picture — in hand, on a
    /// picture that is turned or keystoned? Then the window on screen is the
    /// outline's box rather than the frame (`preview_crop`), and the picture
    /// is drawn to its own edge (`draw_item_turned`).
    fn showing_outline(&self) -> bool {
        self.edit_mode
            && self.showing_edits()
            && !self.edits_are_baked()
            && self.edit.as_ref().is_some_and(|s| s.crop.is_some())
            && !self.preview_geometry().is_identity()
    }

    /// The straighten and keystones the picture on screen is shown through:
    /// the crop tool's live ones while it is out, the document's otherwise,
    /// and none when the edits are not being shown or are already baked into
    /// the pixels — the same answers `preview_crop` gives, for the same
    /// reasons.
    fn preview_geometry(&self) -> dlv_doc::edit::Geometry {
        let Some(state) = &self.edit else {
            return Default::default();
        };
        if !self.showing_edits() || self.edits_are_baked() || !state.media.has_straighten() {
            return Default::default();
        }
        match (&state.crop, self.edit_mode) {
            (Some(c), true) => c.geometry(),
            _ => state.doc.geometry(),
        }
    }

    /// Is the crop tool's band up — the aspect lock and the ×, and the angle
    /// ruler on something that straightens? Only in edit mode, with the crop
    /// tool in hand: a clip's crop has the lock too, and needs the way to
    /// turn it off as much as a still's does.
    fn ruler_shown(&self) -> bool {
        self.cropping()
    }

    /// The band's layout in `area` — the stage the band was taken off.
    fn band_layout(&self, area: egui::Rect) -> straighten::RulerLayout {
        let state = self.edit.as_ref();
        let straight = state.is_some_and(|s| s.media.has_straighten());
        let menu = state.and_then(|s| s.crop.as_ref()).is_some_and(|c| c.menu);
        straighten::layout(area, straight, menu)
    }

    /// What kind of document is on screen, whether or not edit mode is open —
    /// which is the question `g` asks in view mode.
    fn view_kind(&self) -> Option<DocKind> {
        match self.library.get(&self.path()) {
            Some(Doc::Still(_)) => Some(DocKind::Still),
            Some(Doc::Animated(_)) => Some(DocKind::AnimatedStill),
            Some(Doc::Temporal(info)) => Some(info.kind),
            Some(Doc::Vector(info)) => Some(info.kind),
            Some(Doc::Model(_)) => Some(DocKind::Model),
            None => None,
        }
    }

    /// The chapters of the file on screen. Empty for everything that is not a
    /// chaptered container, which is nearly everything.
    fn view_chapters(&self) -> std::sync::Arc<[dv_media::Chapter]> {
        match self.library.get(&self.path()) {
            Some(Doc::Temporal(info)) => info.chapters.clone(),
            _ => std::sync::Arc::from([] as [dv_media::Chapter; 0]),
        }
    }

    /// What kind of document edit mode is open on. `None` when it is not.
    fn edit_kind(&self) -> Option<DocKind> {
        let path = &self.edit.as_ref()?.path;
        match self.library.get(path) {
            Some(Doc::Still(_)) => Some(DocKind::Still),
            Some(Doc::Animated(_)) => Some(DocKind::AnimatedStill),
            Some(Doc::Temporal(info)) => Some(info.kind),
            Some(Doc::Vector(info)) => Some(info.kind),
            Some(Doc::Model(_)) => Some(DocKind::Model),
            _ => None,
        }
    }

    /// The clip being edited, when there is one: its probe and where the
    /// playhead is. Everything trim-related asks this one question first.
    fn edit_clip(&self) -> Option<(crate::state::TemporalInfo, i64)> {
        let path = &self.edit.as_ref()?.path;
        // A live stream is never a clip: this one `None` is what disables the
        // trim, the cuts, the marks, `[`/`]` and `save_clip` in a stroke.
        if dv_media::is_stream_url(path) {
            return None;
        }
        let Some(Doc::Temporal(info)) = self.library.get(path) else {
            return None;
        };
        let at = self
            .player
            .as_ref()
            .filter(|p| p.kind().is_some())
            .map(Player::position_us)
            .unwrap_or(0);
        let end = info.duration_us.max(0);
        Some((info.clone(), at.clamp(0, end)))
    }

    /// Is the annotation-duration number open for typing? While it is, it owns
    /// the keyboard (`route_keys`).
    fn editing_duration(&self) -> bool {
        self.edit_mode
            && self
                .edit
                .as_ref()
                .is_some_and(|s| s.duration_field.is_some())
    }

    /// Tell the edit session what time it is.
    ///
    /// Restated every frame rather than at the `Tab`, for the reason the swipe
    /// rule is: there is then no path into or out of edit mode, and no seek,
    /// that can leave the annotations reading the playhead of a moment ago. A
    /// document with no transport gets `None`, which is what makes every
    /// annotation on it timeless.
    fn sync_edit_clock(&mut self) {
        let clock = self.edit_clip().map(|(info, at)| crate::edit::Clock {
            now_us: at,
            end_us: info.duration_us.max(0),
        });
        if let Some(state) = &mut self.edit {
            state.set_clock(clock);
            // A mark the playhead has run past is no longer on screen, so it
            // cannot still be wearing handles.
            state.prune_selection();
        }
    }

    /// Tell the edit session which page it is looking at.
    ///
    /// Restated every frame, for the reason [`Self::sync_edit_clock`] is: a
    /// page turn is allowed in edit mode and means exactly one thing — which
    /// marks are on screen — so no path through a turn may leave the overlay
    /// drawing the page before it.
    fn sync_edit_page(&mut self) {
        let page = self
            .vector
            .as_ref()
            .filter(|v| self.edit.as_ref().is_some_and(|s| s.path == v.path))
            .map(|v| v.page);
        if let Some(state) = &mut self.edit {
            state.set_page(page);
            // A mark on the page you just turned away from cannot still be
            // wearing handles.
            state.prune_selection();
        }
    }

    /// Does the file on screen have anything transparent in it — and therefore
    /// is there a background for `b` to put behind it (§6 M12)?
    ///
    /// **One pass over the pixels, remembered by path.** A 4000×3000 still is
    /// twelve million alpha bytes and the answer never changes while the file
    /// is on screen, so it is computed the first time anybody asks and kept
    /// until the file does.
    ///
    /// A **drawing** answers yes without being looked at: an SVG's background
    /// is whatever is behind it by construction (`vector::svg` stopped painting
    /// one in M12), and an icon that happens to have an opaque rectangle across
    /// it is still a file where the question makes sense.
    fn content_is_transparent(&mut self) -> bool {
        let path = self.path();
        if let Some((known, answer)) = &self.transparency {
            if *known == path {
                return *answer;
            }
        }
        let answer = match self.library.get(&path) {
            Some(Doc::Still(frame)) => frame.rgba.as_chunks::<4>().0.iter().any(|p| p[3] < 255),
            Some(Doc::Animated(anim)) => dlv_doc::animsave::has_transparency(anim),
            Some(Doc::Vector(info)) => info.kind == DocKind::Svg,
            _ => false,
        };
        self.transparency = Some((path, answer));
        answer
    }

    /// Where the picture is on screen this frame, and which part of it is
    /// showing — see `edit/mod.rs`. `None` when there is nothing to map onto.
    /// The crop the *preview* is showing through, which is the document's crop
    /// except while the crop tool is in hand.
    ///
    /// The crop is non-destructive until save, and that has to be visible:
    /// with the crop tool out you see the **whole source** with the rectangle
    /// drawn on it, so a crop can be pulled back open however many times you
    /// come back to it; with any other tool you see the cropped picture, which
    /// is what the file will look like. Nothing about the document changes
    /// between the two — only which rectangle the viewer calls "the content".
    ///
    /// A turned or keystoned picture's whole source is its outline, which
    /// reaches past the grid, so with the crop tool out the content is the
    /// outline's box: all of the picture a crop can be put on, and the blank
    /// round it, which the crop overlay puts back to the stage.
    fn preview_crop(&self) -> Option<dlv_doc::edit::Rect> {
        let state = self.edit.as_ref()?;
        if !self.showing_edits() {
            return None;
        }
        // Preview mode's bake already cropped the pixels; cropping the crop
        // would show a corner of a corner.
        if self.edits_are_baked() {
            return None;
        }
        // A straightened picture is shown through its frame: the turn leaves
        // blank corners outside it, and nothing outside it is in the file.
        // Level, the frame is the whole picture and this is `None` as ever.
        let geometry = self.preview_geometry();
        if self.showing_outline() {
            return self.crop_bounds().map(|b| b.rect);
        }
        let frame = (!geometry.is_identity())
            .then(|| self.frame_at(geometry))
            .flatten();
        if self.edit_mode && state.crop.is_some() {
            return frame;
        }
        state.doc.crop.or(frame)
    }

    /// The same crop, in the units the *texture* is measured in.
    ///
    /// Everything with pixels of its own stores its crop in those pixels and
    /// this is the identity. A **page** stores it in points (`edit_bounds`),
    /// and the raster on screen is the page at 96 dpi — so the one place the
    /// two units meet is here, on the way to `draw_item`'s UV window and to
    /// the gesture layer's content size. `Mapping` is untouched by it: it works
    /// in the annotation's own space, which is the point of having one.
    fn preview_crop_px(&self) -> Option<dlv_doc::edit::Rect> {
        let crop = self.preview_crop()?;
        let Some(view) = &self.vector else {
            return Some(crop);
        };
        // A page's own space starts at its corner; a **drawing's** viewBox can
        // start anywhere at all, so the origin comes off before the scale goes
        // on. That is the whole difference between the two documents here.
        let (ox, oy, pw, ph) = match view.info.view_box {
            Some(b) => (b.x0, b.y0, b.width(), b.height()),
            None => {
                let (w, h) = view.info.page_size(view.page);
                (0.0, 0.0, w, h)
            }
        };
        let (nw, nh) = view.nominal();
        let kx = nw as f32 / pw.max(1.0);
        let ky = nh as f32 / ph.max(1.0);
        Some(dlv_doc::edit::Rect {
            x0: (crop.x0 - ox) * kx,
            y0: (crop.y0 - oy) * ky,
            x1: (crop.x1 - ox) * kx,
            y1: (crop.y1 - oy) * ky,
        })
    }

    /// Is the picture on screen the **edited** one?
    ///
    /// Preview mode is not "the file before you touched it" — it is edit mode
    /// with the chrome taken away, which is the only thing that makes it worth
    /// having: what you see is what `s` would write. The one way back to the
    /// source is [`Self::bypass`] — hold the pointer down on the picture — so
    /// the before and the after are one gesture apart with nothing saved.
    fn showing_edits(&self) -> bool {
        !self.bypass && self.edit.is_some()
    }

    /// Are the edits already *in* the pixels on screen? Then nothing may apply
    /// them a second time — no crop window, no annotation overlay.
    fn edits_are_baked(&self) -> bool {
        if self.edit_mode || !self.showing_edits() {
            return false;
        }
        let Some(state) = &self.edit else {
            return false;
        };
        if state.doc.is_clean() {
            return false;
        }
        match self.edit_kind() {
            Some(DocKind::Still) => self.baked_still().is_some(),
            // An animated still bakes frame by frame on its way to the
            // texture (`AnimState::tick`), so by the time anything draws it,
            // it already carries everything.
            Some(DocKind::AnimatedStill) => true,
            // A clip has no CPU bake: its grade rides the frame shader and its
            // crop is still a window on the source, and its annotations are
            // painted over the top by egui — in preview mode as in edit mode,
            // because only the frames the walk writes ever carry them in
            // pixels.
            _ => false,
        }
    }

    /// The still preview's baked texture, when it is current.
    fn baked_still(&self) -> Option<&Texture> {
        let state = self.edit.as_ref()?;
        let bake = self.preview_bake.as_ref()?;
        (bake.path == state.path && bake.doc == state.doc).then_some(&bake.texture)
    }

    /// Preview mode's exact answer, through the save's own bake. Only a still
    /// goes through here; an animation bakes per frame and a clip does not
    /// bake at all.
    ///
    /// **The bake is off the event loop** (`export::PreviewBaker`). It is the
    /// same per-pixel grade, annotation raster and crop the *save* runs, on a
    /// 60-megapixel photograph, restarted by every keystroke that touches the
    /// document — the one place in the app where a single frame's work is
    /// measured in hundreds of milliseconds. Until it lands, the live preview
    /// stands in, which is the same picture edit mode shows and differs only
    /// in that `Pixelate` draws as its shaded grid rather than the real mosaic
    /// (`tick_grade` keeps the graded texture alive here for exactly that).
    fn tick_preview_bake(&mut self, ctx: &egui::Context) {
        // Taken whatever mode we are in now: a bake that finished after a Tab
        // is still the right answer for the document it names, and one that
        // finished after an edit has to be dropped rather than left to be
        // uploaded later against a document it was never baked from.
        if let Some(done) = self.pending_bake.take() {
            self.accept_bake(ctx, done);
        }
        if self.edit_mode || self.bypass {
            return;
        }
        let Some(state) = &self.edit else {
            self.preview_bake = None;
            return;
        };
        if state.doc.is_clean() || self.edit_kind() != Some(DocKind::Still) {
            self.preview_bake = None;
            return;
        }
        // **Compared before anything is cloned.** This runs every frame and
        // the answer is almost always "what is on screen is already right";
        // cloning the path and the whole document to find that out was a
        // per-frame allocation for a question a borrow can answer.
        if self
            .preview_bake
            .as_ref()
            .is_some_and(|b| b.path == state.path && b.doc == state.doc)
        {
            return;
        }
        if self
            .baker
            .as_ref()
            .is_some_and(|b| b.asked_for(&state.path, &state.doc))
        {
            return;
        }
        let Some(frame) = self.library.still(&state.path).cloned() else {
            return;
        };
        let (path, doc) = (state.path.clone(), state.doc.clone());
        self.ensure_baker();
        if let Some(baker) = &mut self.baker {
            baker.submit(path, doc, frame);
        }
    }

    /// The bake worker, built on the first preview bake of the session — the
    /// same "pay for the thread when it is first wanted" `ensure_saver` uses.
    fn ensure_baker(&mut self) {
        if self.baker.is_some() {
            return;
        }
        let waker = self.library.waker_handle();
        self.baker = Some(crate::export::PreviewBaker::new(std::sync::Arc::new(
            move || {
                if let Some(w) = waker.get() {
                    w();
                }
            },
        )));
    }

    /// A finished bake, on its way to a texture — or dropped, when the
    /// document moved on while it ran.
    fn accept_bake(&mut self, ctx: &egui::Context, done: crate::export::BakeDone) {
        let current = self
            .edit
            .as_ref()
            .is_some_and(|s| s.path == done.path && s.doc == done.doc);
        if !current {
            return;
        }
        let Some(baked) = done.baked else {
            // The bake failed: whatever is on screen is a picture of an older
            // document, and the live preview is the honest fallback.
            self.preview_bake = None;
            return;
        };
        // Through the same limit `upload` respects. A bake is at the source's
        // own resolution, and a 9000 px photograph is past what the device can
        // hold — which wgpu answers with a validation *panic*. The texture is
        // the shrunk one and the size is the real one, exactly as a still's
        // is: the number is the picture's, the pixels are what will fit.
        let max = ctx.input(|i| i.max_texture_side).max(1) as u32;
        let shrunk = crate::state::fit_within(baked.width, baked.height, &baked.rgba, max);
        let (tw, th, pixels) = match &shrunk {
            Some(img) => (img.width(), img.height(), img.as_raw().as_slice()),
            None => (baked.width, baked.height, baked.rgba.as_slice()),
        };
        let image = egui::ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], pixels);
        let handle = ctx.load_texture("preview", image, egui::TextureOptions::LINEAR);
        self.preview_bake = Some(PreviewBake {
            path: done.path,
            doc: done.doc,
            texture: Texture {
                id: handle.id(),
                _handle: Some(handle),
                size: (baked.width, baked.height),
                // The bake orients the pixels; drawing them through a second
                // rotation would undo its work.
                orientation: Orientation::Normal,
                // …and the edit's rotation is in them too, for the same reason.
                user: Orientation::Normal,
            },
        });
    }

    /// The hold that peels the edits off (`BYPASS_HOLD`).
    ///
    /// A press under `gesture::TAP_DURATION` is still a click and still plays
    /// or pauses a clip; past `BYPASS_HOLD` the same press means "show me the
    /// file". The two never fight because they are different lengths of the
    /// same gesture, which is what makes one pointer enough for both.
    fn tick_bypass(&mut self, input: &gesture::Input, claimed: bool, scrubbing: bool) {
        // Nothing to peel off, or a tool/scrubber already owns this drag.
        let eligible = self.edit.as_ref().is_some_and(|s| !s.doc.is_clean())
            && !scrubbing
            && !claimed
            && self.rename.is_none()
            && !self.help.open
            && self.saveas.is_none()
            && self.print_dialog.is_none()
            // In edit mode only the hand is free: every other tool's press is
            // the start of an annotation.
            && (!self.edit_mode || self.edit.as_ref().is_some_and(|s| !s.tool.claims_drag()));
        if !eligible || !input.pointer_down {
            self.press_started = None;
            self.bypass = false;
            return;
        }
        let Some(p) = input.pointer else { return };
        let pos = egui::pos2(p.x, p.y);
        if input.pointer_pressed || self.press_started.is_none() {
            self.press_started = Some((input.now, pos));
            self.bypass = false;
            return;
        }
        let Some((at, from)) = self.press_started else {
            return;
        };
        // A drag is a drag, not a hold: travel past the commit threshold hands
        // the press back to the gesture machine.
        if (pos - from).length() > gesture::DRAG_THRESHOLD {
            self.press_started = None;
            self.bypass = false;
            return;
        }
        self.bypass = input.now.duration_since(at) >= BYPASS_HOLD;
    }

    fn mapping(&self, area: egui::Rect, now: Instant) -> Option<Mapping> {
        Some(self.mapping_of(self.edit_bounds()?, area, now))
    }

    /// The quad a picture of `bounds` occupies on screen, under the view
    /// transform and whatever slide is running.
    ///
    /// Split out of [`App::mapping`] for the one caller that has no edit
    /// session to ask for the bounds: a form field is answered in **view
    /// mode**, before there is a session and often without ever opening one
    /// (`App::field_mapping`).
    fn mapping_of(&self, bounds: dlv_doc::edit::Rect, area: egui::Rect, now: Instant) -> Mapping {
        let content = self.preview_crop().unwrap_or(bounds);
        let offset = egui::vec2(
            self.gestures.handoff_offset(now),
            self.gestures.dismiss_offset(now) + self.gestures.page_offset(now),
        );
        Mapping::new(area, content, self.gestures.view(), offset)
    }

    /// The page on screen, mapped from its own points — the space a form field
    /// is measured in (`dlv_doc::form::Field::rect`).
    fn field_mapping(&self, area: egui::Rect, now: Instant) -> Option<Mapping> {
        let view = self.vector.as_ref()?;
        let (w, h) = view.info.page_size(view.page);
        Some(self.mapping_of(dlv_doc::edit::Rect::from_size(w, h), area, now))
    }

    /// One frame of a scripted `drag=` (§8), or `None` when no script is
    /// playing one.
    ///
    /// Whoever asks for it **consumes** it, so exactly one caller may: the edit
    /// layer takes it while edit mode or the export dialog is up, and `frame`
    /// takes it in view mode and hands the same pointer to every view-mode
    /// layer — the page number, the form (§6 M8) and the page's links. Two
    /// *callers* stepping the same drag would each see half its phases; several
    /// *layers* reading one stepped pointer is exactly what a real hand is, and
    /// which of them acts on it is the same one-press-one-layer question a hand
    /// asks.
    fn scripted_pointer(&mut self) -> Option<crate::edit::Pointer> {
        let (pointer, more) = self.synth.as_mut()?.step();
        if !more {
            self.synth = None;
            // **The hand does not leave the window when the drag ends**, and
            // neither does this: a scripted drag leaves its pointer resting
            // where it finished, so the control it landed on stays hovered
            // long enough for the step's screenshot to catch what a hover
            // looks like. Without it every scripted shot is of cold chrome,
            // and a tooltip is a thing no script could ever photograph.
            self.synth_rest = pointer.pos;
        } else {
            self.synth_rest = None;
        }
        Some(pointer)
    }

    /// The edit layer's share of the pointer. Returns true when it took the
    /// drag, so the gesture machine does not also get it.
    fn edit_pointer(&mut self, area: egui::Rect, input: &gesture::Input) -> bool {
        // Save-as opens in preview mode too — the edits are just as visible
        // there, which is the whole point of preview mode showing them — so
        // the modal has to be able to take the pointer with edit mode off.
        // Everything past its branch is genuinely edit-only.
        if !self.edit_mode
            && self.saveas.is_none()
            && self.sigpad.is_none()
            && self.print_dialog.is_none()
        {
            return false;
        }
        // A scripted drag replaces the real pointer wholesale (§8).
        let mut pointer = match self.scripted_pointer() {
            Some(p) => p,
            None => crate::edit::Pointer {
                pos: input.pointer.map(|p| area.center() + egui::vec2(p.x, p.y)),
                down: input.pointer_down,
                pressed: input.pointer_pressed,
                released: input.pointer_released,
                double: input.pointer_double,
                shift: input.shift,
            },
        };
        let Some(pos) = pointer.pos else { return false };

        // Save-as is modal: clicks land on it and on nothing else. Every
        // control wears the toolbar's hover, press and cursor, through the
        // same tracker — a modal that only answers the keyboard is a modal
        // that catches the hand that reached for the mouse.
        if self.sigpad.is_some() {
            return self.signature_pad_pointer(area, &pointer);
        }
        if self.saveas.is_some() {
            return self.save_as_pointer(area, &pointer, input.now);
        }
        if self.print_dialog.is_some() {
            return self.print_dialog_pointer(area, &pointer);
        }

        // A drag along the angle ruler is the ruler's wherever the hand
        // wanders, over the toolbar included, until it is let go.
        if self.ruler_dragging() {
            return self.ruler_pointer(area, &pointer);
        }

        // The chrome first: a click on the toolbar is not a click on the
        // picture. (The grade panel is chrome too, and has already had its
        // turn — `grade_panel_pointer`, before every layer.)
        let bar = {
            let painter = self
                .egui_ctx()
                .filter(|_| self.editbar_shown())
                .map(|ctx| ctx.layer_painter(egui::LayerId::background()));
            match (&self.edit, painter) {
                (Some(state), Some(p)) => Some(ui::editbar::layout(area, state, &p)),
                _ => None,
            }
        };
        if let Some(bar) = &bar {
            let over = ui::editbar::hit(bar, pos);
            let covers = ui::editbar::covers(bar, pos);
            if covers {
                self.bar_hot = over;
                // `delightful-ui` §2: anything clickable says so before it is
                // clicked. The plate between two buttons is not clickable.
                self.cursor = Some(match over {
                    Some(_) => egui::CursorIcon::PointingHand,
                    None => egui::CursorIcon::Default,
                });
            }
            if covers || self.bar_press.is_some() {
                // The two slots with a menu behind them act on *release*, so
                // that holding them can mean something else — Photoshop's
                // rule, and the only way one button can be both "the shape I
                // had" and "the shape list".
                if let (true, Some(hit)) = (pointer.pressed, over) {
                    self.bar_press = Some((hit, input.now, false));
                    if !defers_to_hold(hit) {
                        self.editbar_action(hit, input.now);
                    }
                }
                // ── The scrubbable number ───────────────────────────────────
                //
                // One press means two things, told apart by whether it moves:
                // a press that travels is a scrub, a press that does not is a
                // click and opens the field for typing. Exactly the shape the
                // shape slot and the save button already use for press-versus-
                // hold, with distance standing in for time.
                if let Some(scrub) = &mut self.duration_scrub {
                    if pointer.down {
                        let dx = pos.x - scrub.from_x;
                        if dx.abs() >= ui::editbar::DURATION_SCRUB_THRESHOLD {
                            scrub.moved = true;
                        }
                        if scrub.moved {
                            let next = ui::editbar::duration_scrubbed(scrub.from_us, dx);
                            if let Some(state) = &mut self.edit {
                                state.set_annot_duration(next);
                            }
                        }
                    }
                    self.cursor = Some(egui::CursorIcon::ResizeHorizontal);
                } else if over == Some(ui::editbar::Hit::Duration) {
                    // The double-arrow that says "drag me sideways" — the one
                    // cursor a scrubbable number is recognized by.
                    self.cursor = Some(match self.editing_duration() {
                        true => egui::CursorIcon::Text,
                        false => egui::CursorIcon::ResizeHorizontal,
                    });
                }
                if pointer.pressed && over == Some(ui::editbar::Hit::Duration) {
                    let from_us = self
                        .edit
                        .as_ref()
                        .map(|s| s.annot_duration_us)
                        .unwrap_or_default();
                    self.duration_scrub = Some(DurationScrub {
                        from_x: pos.x,
                        from_us,
                        moved: false,
                    });
                }
                if pointer.released {
                    if let Some(scrub) = self.duration_scrub.take() {
                        // Never traveled: it was a click, and a click on a
                        // number means "let me type one".
                        if !scrub.moved && over == Some(ui::editbar::Hit::Duration) {
                            if let Some(state) = &mut self.edit {
                                if state.duration_field.is_none() {
                                    annotate::commit_text(state);
                                    // Every dropdown *but* the stroke one: the
                                    // number is a row of that plate, and
                                    // closing it would be closing the thing
                                    // being clicked.
                                    state.close_other_menus();
                                    state.open_duration_field();
                                }
                            }
                        }
                    }
                }
                // A press on any *other* control lands what is in the field —
                // the same "click away to stop typing" the annotation field
                // has, and the reason this one needs no close button.
                if pointer.pressed && over != Some(ui::editbar::Hit::Duration) {
                    if let Some(state) = &mut self.edit {
                        state.close_duration_field(true);
                    }
                }
                // The hold itself, measured while the button is still down.
                if pointer.down {
                    if let Some((hit, at, opened)) = self.bar_press {
                        if !opened && input.now.duration_since(at) >= MENU_HOLD {
                            if let Some(state) = &mut self.edit {
                                match hit {
                                    ui::editbar::Hit::Tool(t) if t.is_shape() => {
                                        state.close_menus();
                                        state.shape_menu_open = true;
                                    }
                                    ui::editbar::Hit::Tool(Tool::Signature) => {
                                        state.close_menus();
                                        state.signature_menu_open = true;
                                    }
                                    // …and only where there is a rotation to
                                    // offer: on a page a held crop is a held
                                    // crop, with nothing behind it.
                                    ui::editbar::Hit::Tool(Tool::Crop)
                                        if state.media.has_orient() =>
                                    {
                                        state.close_menus();
                                        state.crop_menu_open = true;
                                    }
                                    ui::editbar::Hit::Save => {
                                        state.close_menus();
                                        state.save_menu_open = true;
                                    }
                                    _ => {}
                                }
                            }
                            self.bar_press = Some((hit, at, true));
                        }
                    }
                }
                if pointer.released {
                    if let Some((hit, _, opened)) = self.bar_press.take() {
                        if opened {
                            // Pressed, held until the list appeared, and let go
                            // over one of its rows: one gesture, one choice.
                            if matches!(
                                over,
                                Some(ui::editbar::Hit::Shape(_))
                                    | Some(ui::editbar::Hit::Crop(_))
                                    | Some(ui::editbar::Hit::Signature(_))
                                    | Some(ui::editbar::Hit::SaveAction(_))
                            ) {
                                if let Some(row) = over {
                                    self.editbar_action(row, input.now);
                                }
                            }
                        } else if defers_to_hold(hit) && over == Some(hit) {
                            self.editbar_action(hit, input.now);
                        }
                    }
                }
                if covers {
                    return true;
                }
            }
            // A press anywhere else puts every dropdown away — the same thing
            // clicking off any menu does, and the reason none of them needs a
            // close button of its own.
            if pointer.pressed {
                if let Some(state) = &mut self.edit {
                    state.close_menus();
                    state.close_duration_field(true);
                }
            }
        }
        // The crop tool's angle ruler is chrome too, under the frame.
        if self.ruler_shown() && self.ruler_pointer(area, &pointer) {
            return true;
        }
        // May a drag on empty picture sweep out a selection? Not while the
        // picture is zoomed in: there a drag is a pan, and the pan is the only
        // way to reach the part of the picture that is off screen. At fit
        // there is nothing to pan and — since edit mode gave up the swipe —
        // nothing else the gesture could mean.
        let marquee_allowed = !self.gestures.is_zoomed();
        let Some(mapping) = self.mapping(area, input.now) else {
            return false;
        };
        let Some(full) = self.edit_bounds() else {
            return false;
        };
        // The marks are held to the picture that is there: the straightened
        // frame, which is the whole grid unless the picture is turned. The
        // crop is held to the frame at the angle in hand.
        let bounds = self
            .frame_at(
                self.edit
                    .as_ref()
                    .map_or_else(Default::default, |s| s.doc.geometry()),
            )
            .unwrap_or(full);
        let crop_bounds = self.crop_bounds().unwrap_or_else(|| full.into());
        // **The loupe**, while the grade panel is open: it follows a mouse
        // over the picture, and a drag there is a region to zoom to. It runs
        // before the pipette and stays up for it — a magnifier is the best
        // help there is in picking one pixel — but the pipette's click wins.
        if let Some(claimed) = self.loupe_pointer(area, input, &pointer, &mapping) {
            return claimed;
        }
        // **The pipette** has the picture to itself while it is armed: a
        // crosshair over it, and a click on it is the reading — a click off
        // it puts the pipette down. Nothing is drawn and nothing is panned.
        if self.picking_white {
            let over = mapping.screen.contains(pos);
            if over {
                self.cursor = Some(egui::CursorIcon::Crosshair);
            }
            if pointer.pressed {
                if over {
                    self.pick_white_at(mapping.to_image(pos));
                } else {
                    self.picking_white = false;
                }
            }
            return over || pointer.down;
        }
        // Only for measuring text (`annotate::text_extent`) — cloned rather
        // than borrowed because the edit session is about to be borrowed
        // mutably out of the same `self`.
        let ctx = self.egui_ctx();
        // A press that lands outside the picture is not an annotation.
        if pointer.pressed && !mapping.screen.expand(2.0).contains(pos) {
            pointer.pressed = false;
            pointer.down = false;
        }
        let Some(state) = &mut self.edit else {
            return false;
        };
        // What the pointer looks like over the picture: the tool in hand, and
        // — for the hand itself — whether it is holding the picture right now.
        let over_picture = mapping.screen.expand(2.0).contains(pos);
        let tool_cursor = match (state.tool, pointer.down) {
            (Tool::Pan, true) => egui::CursorIcon::Grabbing,
            (tool, _) => tool.cursor(),
        };
        if state.tool == Tool::Crop {
            // The armed level has the picture to itself, as the pipette does:
            // a drag on it is a line to level by, not a crop.
            if state.crop.as_ref().is_some_and(|c| c.level.is_some()) {
                let time = ctx
                    .as_ref()
                    .map(|c| c.input(|i| i.time))
                    .unwrap_or_default();
                let claimed = straighten::level_pointer(state, &mapping, &pointer, full, time);
                if over_picture || pointer.down {
                    self.cursor = Some(egui::CursorIcon::Crosshair);
                }
                return claimed;
            }
            let cursor = state
                .crop
                .as_ref()
                .and_then(|c| crop::hit(c.rect, &mapping, pos))
                .map(crop::Handle::cursor);
            let claimed = crop::update(state, &mapping, &pointer, crop_bounds);
            // A handle that says what it does before it is grabbed is the
            // difference between a crop tool and a rectangle. Off the handles,
            // the crosshair says a fresh rectangle is what a drag would make.
            self.cursor = cursor.or(if over_picture {
                Some(tool_cursor)
            } else {
                None
            });
            return claimed;
        }
        // The hand is left to the gesture layer, which knows whether there is
        // anything to pan — a grab cursor over a picture that is already
        // fitted promises a drag that does not happen.
        if over_picture && state.tool != Tool::Pan {
            self.cursor = Some(tool_cursor);
        }
        // …except over an annotation, where the hand is the selection tool and
        // says so: the move cursor is the promise that this thing can be
        // picked up (`delightful-ui` §2).
        if state.tool == Tool::Pan && over_picture {
            // A handle says what it does before it is grabbed: the corner
            // arrows point the way the *turned* corner does, and the knob
            // wears the grab pair every draggable here wears.
            self.cursor = annotate::pointer_cursor(ctx.as_ref(), state, &mapping, pos)
                // …and over empty picture, the crosshair is what says a drag
                // here sweeps out a selection rather than doing nothing.
                .or(marquee_allowed.then_some(egui::CursorIcon::Crosshair))
                .or(self.cursor);
        }
        annotate::update(
            state,
            &mapping,
            &pointer,
            bounds,
            ctx.as_ref(),
            marquee_allowed,
        )
    }

    /// Is a drag along the angle ruler in progress?
    fn ruler_dragging(&self) -> bool {
        self.edit
            .as_ref()
            .and_then(|s| s.crop.as_ref())
            .is_some_and(|c| c.ruler.is_some())
    }

    /// The angle ruler's share of the pointer (`edit::straighten`). True when
    /// it took it.
    fn ruler_pointer(&mut self, area: egui::Rect, pointer: &crate::edit::Pointer) -> bool {
        let full = self.edit_bounds().unwrap_or_default();
        let time = self
            .gfx
            .as_ref()
            .map(|g| g.egui_ctx.input(|i| i.time))
            .unwrap_or_default();
        let layout = self.band_layout(area);
        let Some(state) = &mut self.edit else {
            return false;
        };
        let was = state.crop.as_ref().map(|c| (c.menu, c.field.is_some()));
        let answer = straighten::ruler_pointer(state, &layout, pointer, full, time);
        self.ruler_hot = answer.hot;
        if answer.cursor.is_some() {
            self.cursor = answer.cursor;
        }
        match answer.clicked {
            Some(straighten::RulerHit::Lock) => self.toggle_crop_lock(),
            Some(straighten::RulerHit::Close) => self.close_crop(),
            Some(straighten::RulerHit::Menu(straighten::MenuItem::Preset(i))) => {
                if let Some(&aspect) = crop::Aspect::PRESETS.get(i) {
                    self.pick_crop_aspect(aspect);
                }
            }
            Some(straighten::RulerHit::Menu(straighten::MenuItem::Custom)) => {
                self.open_crop_field("")
            }
            _ => {}
        }
        // A press that put the menu or the field away was spent doing that,
        // whatever it landed on — a click off a menu is not also a crop.
        let now = self
            .edit
            .as_ref()
            .and_then(|s| s.crop.as_ref())
            .map(|c| (c.menu, c.field.is_some()));
        let dismissed = pointer.pressed
            && matches!((was, now), (Some((m0, f0)), Some((m1, f1))) if (m0 && !m1 || f0 && !f1) && answer.clicked.is_none());
        answer.claimed || dismissed
    }

    /// Is the loupe's state on: the grade panel up over a still, with the
    /// hand — not a tool, not the crop — in hand?
    fn loupe_on(&self) -> bool {
        self.grade_shown()
            && self.editing_still()
            && self
                .edit
                .as_ref()
                .is_some_and(|s| s.tool == Tool::Pan && s.crop.is_none())
    }

    /// The loupe's share of the pointer (`ui::loupe`), while the grade panel
    /// is open on a still. `None` hands the pointer on as if the loupe were
    /// not there — to the pipette when it is armed, and to everything as it
    /// always was for a finger, which pans as it does anywhere else. `Some`
    /// is the answer `edit_pointer` gives: true when the loupe took it.
    ///
    /// For a mouse over the picture: a drag draws a region and letting go
    /// zooms to it, under [`ui::loupe::CLICK_SLOP`] it is a click, a double-
    /// click is one to one and back, and — zoomed in, the primary drag being
    /// spoken for — the middle button pans. Off the picture, and for the
    /// wheel, nothing is taken: the gesture machine zooms as it always does.
    fn loupe_pointer(
        &mut self,
        area: egui::Rect,
        input: &gesture::Input,
        pointer: &crate::edit::Pointer,
        mapping: &Mapping,
    ) -> Option<bool> {
        if !self.loupe_on() {
            self.loupe.select = None;
            self.loupe.hide();
            return None;
        }
        let pos = pointer.pos?;
        let now = self.egui_ctx().map_or(0.0, |c| c.input(|i| i.time));
        let shown = mapping.screen.intersect(area);
        let over = shown.contains(pos);
        if !self.loupe.track(pos, input.touch, now) {
            self.loupe.select = None;
            return None;
        }
        // The middle button pans a zoomed picture, the loupe out of its way.
        if input.middle_down && self.gestures.is_zoomed() {
            self.gestures.pan_by(input.pointer_delta, input);
            self.loupe.hide();
            self.cursor = Some(egui::CursorIcon::Grabbing);
            return Some(true);
        }
        if let Some(select) = &mut self.loupe.select {
            select.to = egui::pos2(
                pos.x.clamp(shown.min.x, shown.max.x),
                pos.y.clamp(shown.min.y, shown.max.y),
            );
            self.cursor = Some(egui::CursorIcon::Crosshair);
            if pointer.released || !pointer.down {
                let select = *select;
                self.loupe.select = None;
                let fitted = gesture::fit_size(input.content, input.viewport);
                let view = self.gestures.view();
                if select.is_drag() {
                    let to = ui::loupe::zoom_to_rect(view, select.rect(), area, fitted);
                    self.gestures.animate_to(to, input.now);
                } else if self.loupe.click(pos, now) {
                    let anchor = pos - area.center();
                    let to = ui::loupe::double_click_view(
                        view,
                        mapping.scale(),
                        Vec2::new(anchor.x, anchor.y),
                        area,
                        fitted,
                    );
                    self.gestures.animate_to(to, input.now);
                }
            }
            return Some(true);
        }
        // A held compare is a glance, and the loupe would be in its way; a
        // latched one is for looking into the before, loupe and all.
        if over && self.before() != Some(ui::gradepanel::Before::Held) {
            self.loupe.hover = Some(pos);
        } else {
            self.loupe.hide();
        }
        if self.picking_white {
            return None;
        }
        if over {
            self.cursor = Some(egui::CursorIcon::Crosshair);
        }
        if pointer.pressed && over {
            self.loupe.select = Some(ui::loupe::Select { from: pos, to: pos });
            return Some(true);
        }
        Some(false)
    }

    /// The loupe and the region being dragged out, over the picture.
    fn draw_loupe(&self, painter: &egui::Painter, area: egui::Rect, now: Instant) {
        if !self.loupe_on() {
            return;
        }
        if let Some(select) = &self.loupe.select {
            ui::loupe::draw_select(painter, area, select);
            return;
        }
        let Some(pos) = self.loupe.hover else { return };
        let Some(ctx) = self.egui_ctx() else { return };
        let time = ctx.input(|i| i.time);
        match self.loupe.next_change(time) {
            Some(wait) if wait <= 0.0 => ctx.request_repaint(),
            Some(wait) => ctx.request_repaint_after(Duration::from_secs_f64(wait)),
            None => {}
        }
        let alpha = self.loupe.opacity(time);
        if alpha <= 0.0 {
            return;
        }
        // What the picture on screen is drawn from (`draw_item_turned`'s
        // texture, and its display grid), so the loupe is the same picture —
        // under a latched compare, the before.
        let graded = self.graded.as_ref().filter(|_| !self.comparing());
        let Some(tex) = graded.or(self.image.as_ref()) else {
            return;
        };
        let Some(mapping) = self.mapping(area, now) else {
            return;
        };
        let full = tex.display_size();
        let sampler = ui::loupe::Sampler {
            at: mapping.to_image(pos),
            zoom: ui::loupe::magnification(mapping.scale()),
            turn: dlv_doc::edit::Straighten::of(self.preview_geometry(), full.x, full.y),
            full: (full.x, full.y),
            orientation: tex.effective(),
        };
        let center = ui::loupe::place(pos, area);
        ui::loupe::draw(
            &painter.with_clip_rect(area),
            center,
            alpha,
            tex.id,
            &sampler,
            mapping.content,
            BG,
        );
    }

    /// One toolbar control, activated. Every arm goes through the same method
    /// the keystroke does, so the strip cannot drift from the keymap — it *is*
    /// the keymap, with pictures on.
    fn editbar_action(&mut self, hit: ui::editbar::Hit, now: Instant) {
        use ui::editbar::{Action, Hit, SaveItem};
        match hit {
            // The signature button is not "arm the signature tool", it is
            // "sign this" — and with nothing adopted the honest answer to that
            // is the card asking *with what*. The key, the menu row and this
            // button therefore all end in `arm_signature`; a button that armed
            // an empty hand while `n` opened the modal was two answers to one
            // question.
            Hit::Tool(Tool::Signature) => self.arm_signature(),
            Hit::Tool(tool) => self.set_tool(tool),
            // Picking a shape both arms it and makes it the one the slot wears
            // from now on.
            Hit::Shape(tool) => self.set_tool(tool),
            Hit::ShapeMenu => {
                if let Some(state) = &mut self.edit {
                    let open = state.shape_menu_open;
                    state.close_menus();
                    state.shape_menu_open = !open;
                }
            }
            Hit::CropMenu => {
                if let Some(state) = &mut self.edit {
                    let open = state.crop_menu_open;
                    state.close_menus();
                    state.crop_menu_open = !open;
                }
            }
            // A row of that list. **Unlike the shape list these are not modes**:
            // every one of them is a verb, so the picture turns under the
            // pointer and the list closes, which is what a menu of verbs does.
            // The crop itself is not here — it is the button in front of the
            // list, handled by `Hit::Tool` above.
            Hit::Crop(item) => {
                let orient = self.edit.as_ref().map(|s| s.doc.orient).unwrap_or_default();
                match item.delta(orient) {
                    Some(delta) => self.reorient(delta),
                    // The row the picture is already on: closing the menu is
                    // the whole of the answer, and it is not an undo step for
                    // a change that did not happen.
                    None => {
                        if let Some(state) = &mut self.edit {
                            state.close_menus();
                        }
                    }
                }
            }
            Hit::SignatureMenu => {
                if let Some(state) = &mut self.edit {
                    let open = state.signature_menu_open;
                    state.close_menus();
                    state.signature_menu_open = !open;
                }
            }
            // Picking a signature both arms the tool and makes that one the
            // slot's — the shape slot's rule exactly.
            Hit::Signature(row) => {
                // The list stays up for a **removal** and closes for anything
                // else: tidying is plural — the second name you spelled wrong
                // is right under the first — and a dropdown that shut after
                // every `×` would make you re-open it to finish the job.
                let tidying = matches!(row, ui::editbar::SignatureRow::Remove(_));
                if let Some(state) = &mut self.edit {
                    if !tidying {
                        state.close_menus();
                    }
                }
                match row {
                    ui::editbar::SignatureRow::Pick(i) => {
                        if let Some(state) = &mut self.edit {
                            state.signature = Some(i);
                        }
                        self.set_tool(Tool::Signature);
                    }
                    ui::editbar::SignatureRow::Remove(i) => self.forget_signature(i),
                    ui::editbar::SignatureRow::Adopt => self.open_signature_pad(),
                }
            }
            // Picking a color closes the menu: a dropdown that stays open
            // after it has been used is a dropdown you have to dismiss.
            //
            // **Except this one**, which is three settings in one plate. You
            // pick a color and then look at the widths, in that color, right
            // underneath — closing after the first of the three would make the
            // second and third cost a second trip. It shuts when you click off
            // it, the way the plate's own dead space no longer does anything.
            Hit::Color(i) => {
                if let Some(state) = &mut self.edit {
                    state.set_color(i);
                }
            }
            Hit::Stroke => {
                if let Some(state) = &mut self.edit {
                    let open = state.stroke_menu_open;
                    state.close_menus();
                    state.stroke_menu_open = !open;
                }
            }
            Hit::Size(size) => {
                if let Some(state) = &mut self.edit {
                    state.size = size;
                }
            }
            // Dead space inside the stroke plate: swallowed on purpose, so a
            // near miss does not shut the menu out from under the pointer.
            Hit::StrokeDead => {}
            // The one-shot keys, as buttons.
            Hit::Action(action) => match action {
                Action::SetIn => self.set_mark(true),
                Action::SetOut => self.set_mark(false),
                Action::Cut => self.cut_button(),
                Action::Grade => self.toggle_grade(),
            },
            // The X at the head of the strip.
            Hit::Chip => self.leave_edit(),
            Hit::Save => self.save_edits(Dest::Versioned, None),
            Hit::SaveMenu => {
                if let Some(state) = &mut self.edit {
                    let open = state.save_menu_open;
                    state.close_menus();
                    state.save_menu_open = !open;
                }
            }
            // A value dragged rather than an action fired: the press only starts
            // the gesture, and the block below reads the pointer's x against the
            // track for as long as it is held.
            Hit::Duration => {}
            // The export dialog's own rows are picked where they are hit
            // (`edit_pointer`), and the page number is scrubbed and typed into
            // where *it* is (`page_pointer`); this is only the toolbar's
            // dispatcher, and neither control is on the toolbar.
            Hit::ExportRow(_) | Hit::Page => {}
            Hit::SaveAction(item) => {
                if let Some(state) = &mut self.edit {
                    state.close_menus();
                }
                match item {
                    SaveItem::Save => self.save_edits(Dest::Versioned, None),
                    SaveItem::Overwrite => self.save_edits(Dest::Overwrite, None),
                    SaveItem::Frame => self.save_frame(),
                    SaveItem::SaveAs => self.open_save_as(false),
                    SaveItem::FrameAs => self.open_save_as(true),
                    SaveItem::Discard => self.reset_edits(),
                    SaveItem::CopyImage => self.copy_image(),
                    SaveItem::Trash => self.trash(now),
                }
            }
        }
    }

    /// The grade preview (§4.5): render the picture through the grade shader
    /// when the parameters are not the identity, and hand `draw_content` a
    /// texture. Identity costs nothing — no pass, no texture, no branch on the
    /// draw side beyond an `Option`.
    fn tick_grade(&mut self) {
        // Preview mode's still goes through the CPU bake, which is a superset
        // of this pass — but that bake runs on a worker now, and until it
        // lands the *live* preview is what is on screen. So the graded texture
        // is kept in preview mode too: it costs one shader pass when the
        // parameters change and nothing at all when they do not, and without
        // it every edit would flash the ungraded picture for as long as the
        // bake took. `draw_content` still prefers the bake whenever it is
        // ready, so this is a stand-in and never a second answer.
        if !self.showing_edits() {
            self.rest_grade();
            return;
        }
        // A clip grades through `FRAME_WGSL` in `video.rs`, per decoded frame
        // — there is nothing for the still pipeline to do, and running it
        // would be a second answer to the same question.
        if self.edit_kind().is_some_and(|k| k != DocKind::Still) {
            if self.graded.is_some() {
                self.close_grade();
            }
            return;
        }
        let Some(state) = &self.edit else { return };
        let look = crate::edit::grade::Look {
            clipping: self.clipping,
            ..crate::edit::grade::Look::of(&state.doc)
        };
        // The clipping marks are drawn by the pass, so with them on even an
        // untouched picture goes through it (`GradePreview::update`).
        if look.is_identity() && !look.clipping {
            // Free it *once* on the way back to neutral, not on every frame
            // that happens to be neutral — §4.5's fast path is supposed to
            // cost nothing at all. With the panel open it is only not drawn:
            // a slider dragged through zero is on its way somewhere else.
            self.rest_grade();
            return;
        }
        let path = state.path.clone();
        // The vignette frames the crop, and while the crop tool is in hand
        // that is the rectangle being dragged, so the falloff follows it as it
        // moves. A fresh sweep is not a crop until it is let go of — the same
        // reading `crop::apply` gives it — so until then it is the rectangle
        // that was there before.
        let crop = match &state.crop {
            Some(c) if c.sweeping => Some(c.before),
            Some(c) => Some(c.rect),
            None => state.doc.crop,
        };
        // …and the angle and keystones in hand with it, which turn and warp
        // that rectangle in the source the grade walks.
        let geometry = geometry_in_hand(state);
        let orient = state.doc.orient;
        let Some(frame) = self.library.still(&path).cloned() else {
            return;
        };
        let vignette_frame = dlv_doc::grade::Frame::corrected(
            frame.width,
            frame.height,
            frame.orientation.then(orient),
            crop,
            geometry,
        );
        // **A picture the device cannot hold.** `GradePreview` uploads the
        // source at full resolution, and wgpu answers a texture past
        // `max_texture_dimension_2d` with a *panic*, not a `None` — a 9000 px
        // photograph took the whole app down. Those go ungraded in the live
        // preview; preview mode's bake is on the CPU and still gives the exact
        // answer, which is the picture that matters.
        let too_big = self.gpu().is_some_and(|(device, _, _)| {
            let max = device.limits().max_texture_dimension_2d;
            frame.width > max || frame.height > max
        });
        if too_big {
            if self.graded.is_some() {
                self.close_grade();
            }
            return;
        }
        let mut preview = match self.grade_preview.take() {
            Some(p) => p,
            None => {
                let Some((device, _, _)) = self.gpu() else {
                    return;
                };
                GradePreview::new(device)
            }
        };
        let tex = self.gpu().and_then(|(device, queue, renderer)| {
            preview.update(
                device,
                queue,
                renderer,
                &path,
                frame.width,
                frame.height,
                frame.source(),
                &look,
                vignette_frame,
            )
        });
        self.grade_preview = Some(preview);
        if let Some(tex) = tex {
            self.graded = Some(Texture {
                _handle: None,
                id: tex.id,
                size: (tex.width, tex.height),
                orientation: frame.orientation,
                user: Orientation::Normal,
            });
        }
    }

    /// Ask for the panel's histogram of the look on screen, when the panel is
    /// up on a still and the look, the crop or the file has moved since the
    /// last one was asked for. The count runs on its own thread
    /// (`ui::histogram`); the last answer stays up until the next lands.
    fn tick_histogram(&mut self) {
        if !self.grade_shown() || !self.editing_still() {
            return;
        }
        let Some(state) = &self.edit else { return };
        let Some(frame) = self.library.still(&state.path) else {
            return;
        };
        // The crop as the vignette reads it (`tick_grade`): the rectangle in
        // hand while the crop tool is out, the last one let go of while a
        // fresh one is being swept.
        let crop = match &state.crop {
            Some(c) if c.sweeping => Some(c.before),
            Some(c) => Some(c.rect),
            None => state.doc.crop,
        };
        let key = ui::histogram::Key {
            path: state.path.clone(),
            frame: Arc::as_ptr(frame) as usize,
            grade: state.doc.grade,
            finish: state.doc.finish,
            crop,
            orient: state.doc.orient,
            geometry: geometry_in_hand(state),
        };
        let frame = frame.clone();
        let waker = self.library.waker_handle();
        self.histogram.request(key, &frame, move || {
            Arc::new(move || {
                if let Some(w) = waker.get() {
                    w();
                }
            })
        });
    }

    /// Is the picture being compared — drawn without its look, the grade and
    /// the finish off, the crop and the turn kept?
    fn comparing(&self) -> bool {
        self.before().is_some()
    }

    /// How it is being compared: held (`\` or the panel's button down), or
    /// latched on by a tap (`ui::gradepanel::Compare`).
    fn before(&self) -> Option<ui::gradepanel::Before> {
        let state = self.edit.as_ref().filter(|_| self.grade_shown())?;
        self.grade_panel.before(state)
    }

    /// The compare's key lets go when it comes up, and a latch ends with the
    /// look it was latched on. A closed panel has already put it all down
    /// (`Panel::rest`).
    fn tick_compare(&mut self, ctx: &egui::Context) {
        if !self.grade_shown() {
            return;
        }
        let Some(state) = &self.edit else { return };
        let time = ctx.input(|i| i.time);
        self.grade_panel
            .tick_compare(state, |key| ctx.input(|i| i.key_down(key)), time);
    }

    /// The picture is to be shown ungraded for now: the graded texture is
    /// not drawn, and whether the grade preview keeps what it built is
    /// [`grade_rest`]'s answer — kept while the panel is open on this file,
    /// freed otherwise.
    fn rest_grade(&mut self) {
        let path = self.path();
        let panel_here = self.edit_mode
            && self
                .edit
                .as_ref()
                .is_some_and(|s| s.grade_open && s.path == path);
        let holding = self
            .grade_preview
            .as_ref()
            .is_some_and(GradePreview::is_holding);
        match grade_rest(panel_here, self.graded.is_some(), holding) {
            GradeRest::Hide => self.graded = None,
            GradeRest::Free => self.close_grade(),
            GradeRest::Nothing => {}
        }
    }

    /// Free the graded texture. Like `close_vector`, this invalidates a
    /// registered id, so whatever was holding it stops in the same breath.
    fn close_grade(&mut self) {
        self.graded = None;
        let Some(mut preview) = self.grade_preview.take() else {
            return;
        };
        if let Some((_, _, renderer)) = self.gpu() {
            preview.clear(renderer);
        }
        self.grade_preview = Some(preview);
    }

    // ── Trim and cuts (§6 M5) ──────────────────────────────────────────────

    /// `i` / `o`: the in and out points, at the playhead.
    fn set_mark(&mut self, is_in: bool) {
        let Some((info, at)) = self.edit_clip() else {
            self.toasts
                .notify("Only a clip has an in and an out".to_string(), false);
            return;
        };
        let Some(state) = &mut self.edit else { return };
        let next = trim::set_mark(state.doc.trim, info.duration_us, at, is_in);
        if state.doc.trim == Some(next) {
            return;
        }
        state.checkpoint();
        state.doc.trim = Some(next);
        let doc = state.doc.clone();
        self.toasts.notify(
            format!(
                "{} at {} · {}",
                if is_in { "In" } else { "Out" },
                ui::transport::timecode(at),
                trim::caption(&doc, info.duration_us, None)
            ),
            false,
        );
    }

    /// `;` — drop the cut's start mark at the playhead, move it, or (pressed
    /// on the marked frame) take it back.
    fn cut_start(&mut self) {
        let Some((_, at)) = self.edit_clip() else {
            self.toasts
                .notify("Only a clip has a range to cut".to_string(), false);
            return;
        };
        let Some(pending) = self.edit.as_ref().map(|s| s.pending_cut) else {
            return;
        };
        self.apply_cut_press(trim::start_cut(pending, at));
    }

    /// `'` — commit the cut between the mark and the playhead.
    fn cut_end(&mut self) {
        let Some((_, at)) = self.edit_clip() else {
            self.toasts
                .notify("Only a clip has a range to cut".to_string(), false);
            return;
        };
        let Some(pending) = self.edit.as_ref().map(|s| s.pending_cut) else {
            return;
        };
        self.apply_cut_press(trim::end_cut(pending, at));
    }

    /// The edit bar's one Cut button: `;` with no mark down, `'` with one.
    fn cut_button(&mut self) {
        let pending = self.edit.as_ref().and_then(|s| s.pending_cut);
        if pending.is_some() {
            self.cut_end();
        } else {
            self.cut_start();
        }
    }

    fn apply_cut_press(&mut self, press: trim::CutPress) {
        let Some((info, _)) = self.edit_clip() else {
            return;
        };
        let Some(state) = &mut self.edit else { return };
        match press {
            trim::CutPress::Mark(t) => {
                state.pending_cut = Some(t);
                // Sticky: the cut is *half typed*, and it stays half typed
                // until `'` or Esc says otherwise. A notice that expired after
                // two seconds left the app in a state with nothing on screen
                // to say so — the next press would do something the user had
                // been given no reason to expect.
                self.toasts.notify_sticky(
                    format!(
                        "Cut from {} — ' to end it, ; to move it, Esc to cancel",
                        ui::transport::timecode(t)
                    ),
                    false,
                );
            }
            trim::CutPress::Cancel => {
                state.pending_cut = None;
                self.toasts.notify("Cut canceled".to_string(), false);
            }
            trim::CutPress::NoMark => {
                self.toasts.notify(
                    "No cut started — ; marks where one begins".to_string(),
                    false,
                );
            }
            trim::CutPress::Commit(range) => {
                state.pending_cut = None;
                state.checkpoint();
                state.doc.cuts.push(range);
                let doc = state.doc.clone();
                self.toasts.notify(
                    format!(
                        "Cut {} - {} · {}",
                        ui::transport::timecode(range.0),
                        ui::transport::timecode(range.1),
                        trim::caption(&doc, info.duration_us, None)
                    ),
                    false,
                );
            }
        }
    }

    // ── Printing (`Ctrl`+`p`) ──────────────────────────────────────────────

    /// Why there is nothing to put on paper, or `None` when there is.
    ///
    /// A picture, a page, a drawing and a frame of a clip print. A sound has
    /// no picture at all; a model, a toolpath and a specimen sheet have one
    /// only as a view the app composed, which `s` already writes out. Asked
    /// by the key and by the menu, so the row is never offered for a file the
    /// key would refuse.
    fn print_refusal(&self) -> Option<&'static str> {
        match self.view_kind() {
            None => Some("Nothing to print yet"),
            Some(DocKind::Audio) => Some("Nothing to print for audio"),
            Some(DocKind::Font) => Some("Nothing to print for a font"),
            Some(DocKind::Model)
                if self.model.as_ref().is_some_and(|v| {
                    matches!(v.scene.as_ref(), dlv_doc::model::Scene::Path(_))
                }) =>
            {
                Some("Nothing to print for G-code")
            }
            Some(DocKind::Model) => Some("Nothing to print for a model"),
            // A frame is pulled back out of the *file*, and a stream has none.
            Some(DocKind::Video) if dv_media::is_stream_url(&self.path()) => {
                Some("Nothing to print for a live stream")
            }
            Some(
                DocKind::Still
                | DocKind::AnimatedStill
                | DocKind::Video
                | DocKind::Pdf
                | DocKind::Svg,
            ) => None,
        }
    }

    /// `Ctrl`+`p`: the Print card, for whatever is on screen.
    ///
    /// The only card up once it is: anything else that was asking a question
    /// is put away first. A `Ctrl`+`p` cannot normally arrive while another
    /// card has the keyboard — each one swallows it — but the menu and a debug
    /// script both reach `execute` directly.
    fn open_print_dialog(&mut self) {
        if let Some(why) = self.print_refusal() {
            self.toasts.notify(why, false);
            return;
        }
        let path = self.path();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        // A PDF whose pages have not been counted yet is still a PDF: it gets
        // the Scale row, and a page list once it has pages to list.
        let pdf = (self.view_kind() == Some(DocKind::Pdf)).then(|| {
            self.vector
                .as_ref()
                .map(|v| (v.page_count(), v.page))
                .unwrap_or((1, 0))
        });
        self.saveas = None;
        self.rename = None;
        self.sigpad = None;
        self.menu = None;
        if self.help.open {
            self.help.close();
        }
        // What prints is what is on screen, so a half-typed text mark is
        // committed rather than lost under the card — the signature card's
        // rule, for the same reason.
        if let Some(state) = &mut self.edit {
            state.close_menus();
            annotate::commit_text(state);
            state.close_duration_field(true);
        }
        let waker = self.library.waker_handle();
        self.print_dialog = Some(ui::printdialog::PrintDialog::open(
            name,
            pdf,
            Arc::new(move || {
                if let Some(w) = waker.get() {
                    w();
                }
            }),
        ));
    }

    /// What goes to the printer: the document on screen, gathered the way the
    /// matching save gathers it — `save_edits`, `save_current_frame`,
    /// `save_document`, `save_drawing_image`, `save_video_frame` — edits and
    /// all. `None`, with the reason said, when there is nothing to send yet.
    fn print_source(&mut self) -> Option<crate::export::PrintSource> {
        use crate::export::PrintSource;

        // Every save opens a session first (`execute`), and a print reads its
        // document out of the same place. An untouched file's is empty, which
        // prints the file as it is.
        self.ensure_save_session();
        let path = self.path();
        let edit = self
            .edit
            .as_ref()
            .filter(|s| s.path == path)
            .map(|s| s.doc.clone())
            .unwrap_or_default();
        match self.view_kind()? {
            DocKind::Still => {
                let Some(frame) = self.library.still(&path).cloned() else {
                    self.toasts.notify("Nothing to print yet", true);
                    return None;
                };
                Some(PrintSource::Still { frame, edit })
            }
            // The frame the loop is on, as `save_current_frame` takes it: a
            // gif prints as the picture you are looking at, not its first one.
            DocKind::AnimatedStill => {
                let Some(anim) = self.library.animation(&path).cloned() else {
                    self.toasts.notify("Nothing to print yet", true);
                    return None;
                };
                let index = self
                    .anim
                    .as_ref()
                    .map(|a| anim.frame_at(a.elapsed(Instant::now())))
                    .unwrap_or(0);
                let Some(frame) = anim.frames.get(index) else {
                    self.toasts.notify("Nothing to print yet", true);
                    return None;
                };
                Some(PrintSource::Still {
                    frame: Arc::new(Frame {
                        width: anim.width,
                        height: anim.height,
                        rgba: frame.rgba.clone(),
                        orientation: Orientation::Normal,
                        kind: DocKind::Still,
                        raw: None,
                        profile: None,
                    }),
                    edit,
                })
            }
            DocKind::Pdf => {
                let password = self.library.password(&path);
                Some(PrintSource::Pdf {
                    src: path,
                    edit,
                    password,
                })
            }
            DocKind::Svg => {
                // The region that will be rendered, in the drawing's own
                // units — the crop, if there is one — which is what the scale
                // multiplies. A drawing whose tree has not loaded has no size
                // yet, and a guess at one is a guess at the scale.
                let Some(view_box) = self.vector.as_ref().map(|v| {
                    v.info.view_box.unwrap_or_else(|| {
                        let (w, h) = v.info.page_size(0);
                        dlv_doc::edit::Rect {
                            x0: 0.0,
                            y0: 0.0,
                            x1: w,
                            y1: h,
                        }
                    })
                }) else {
                    self.toasts.notify("Nothing to print yet", true);
                    return None;
                };
                let region = match edit.crop {
                    Some(crop) => crop.clamped_to(view_box),
                    None => view_box,
                };
                let scale = print_scale(Some((region.width(), region.height())));
                Some(PrintSource::Svg {
                    src: path,
                    edit,
                    scale,
                })
            }
            // The playhead is read here, on the event loop, for
            // `save_video_frame`'s reason: what prints is the frame that was
            // showing when the key went down, with the marks visible then.
            DocKind::Video => {
                let Some((_, at)) = self.edit_clip() else {
                    self.toasts.notify("Nothing to print yet", true);
                    return None;
                };
                let mut edit = edit;
                edit.annots.retain(|a| a.visible_at(Some(at)));
                let Some((device, queue)) = self
                    .gfx
                    .as_ref()
                    .map(|g| (g.device.clone(), g.queue.clone()))
                else {
                    self.toasts.notify("Nothing to print yet", true);
                    return None;
                };
                Some(PrintSource::VideoFrame {
                    src: path,
                    at_us: at,
                    edit,
                    device,
                    queue,
                })
            }
            DocKind::Audio | DocKind::Model | DocKind::Font => None,
        }
    }

    /// Enter on the Print card: hand the job to the save worker and put the
    /// card away. Nothing at all while the card is not ready — no printer yet,
    /// its options still on their way, a page range `lp` would refuse — which
    /// is the same thing the grayed button says.
    fn send_to_printer(&mut self) {
        let Some(request) = self.print_dialog.as_ref().and_then(|d| d.request()) else {
            return;
        };
        let name = request.title.clone();
        let printer = request.printer.clone();
        // The card stays up when there is nothing to send yet: `print_source`
        // has said why, and the choices on it are still the ones to print with.
        let Some(source) = self.print_source() else {
            return;
        };
        self.print_dialog = None;
        self.ensure_saver();
        let Some(saver) = &mut self.saver else { return };
        saver.submit(crate::export::Job::Print(Box::new(
            crate::export::PrintJob {
                source,
                request,
                display_name: name.clone(),
            },
        )));
        // Sticky and cancellable like a save's, because until `lp` has it the
        // job is a bake on the save worker like any other.
        self.saving_toast(format!("Sending {name} to {printer}…"));
    }

    /// The pointer, while the Print card is up. Modal, like Save-as: clicks
    /// land on it and on nothing else, a segment or an arrow acts on the
    /// press, the button waits for a release over itself, and a click off the
    /// card closes it.
    fn print_dialog_pointer(&mut self, area: egui::Rect, pointer: &crate::edit::Pointer) -> bool {
        use ui::printdialog::Target;

        let Some(pos) = pointer.pos else { return true };
        let Some(d) = &self.print_dialog else {
            return true;
        };
        let target = ui::printdialog::hit(area, d, pos);
        let covers = ui::printdialog::covers(area, d, pos);
        let key = |t: Target| ui::editbar::Hit::ExportRow(ui::printdialog::hover_id(t));
        self.bar_hot = target.map(key);
        if covers {
            self.cursor = Some(match target {
                Some(Target::Range) => egui::CursorIcon::Text,
                Some(_) => egui::CursorIcon::PointingHand,
                None => egui::CursorIcon::Default,
            });
        }
        if pointer.pressed {
            // The field takes egui's own caret placement from the click, so it
            // wears no press of its own.
            if let Some(t) = target.filter(|t| *t != Target::Range) {
                self.bar_press = Some((key(t), Instant::now(), false));
            }
            match target {
                // The button commits on release, not on press — the press
                // only moves the focus onto it, which is all `press` does
                // with the button.
                Some(t) => {
                    if let Some(d) = &mut self.print_dialog {
                        d.press(t);
                    }
                }
                None if !covers => self.print_dialog = None,
                None => {}
            }
        }
        if pointer.released {
            if let Some((pressed, _, _)) = self.bar_press.take() {
                // The button and the ✕ both wait for a release over
                // themselves, so a press dragged off either does nothing.
                match target {
                    Some(Target::Print) if pressed == key(Target::Print) => self.send_to_printer(),
                    Some(Target::Close) if pressed == key(Target::Close) => {
                        self.print_dialog = None
                    }
                    _ => {}
                }
            }
        }
        true
    }

    /// The Print card's own keyboard — `route_save_as`'s grammar. `↑`/`↓`
    /// (and `Tab`) walk the rows, `←`/`→` move within one, Space presses
    /// whatever is focused, Enter prints from anywhere, Esc closes.
    ///
    /// While the range field has the keyboard the arrows and Space are the
    /// caret's, Esc steps back out to the row instead of closing the card, and
    /// `↑`/`↓` leave the field for the next row — it is a one-line field, and
    /// they have nothing to do in it.
    fn route_print_dialog(&mut self, ctx: &egui::Context) {
        use egui::Key;
        use ui::printdialog::Stop;

        let (down, up, left, right, space, enter, esc) = ctx.input(|i| {
            (
                i.key_pressed(Key::ArrowDown) || (i.key_pressed(Key::Tab) && !i.modifiers.shift),
                i.key_pressed(Key::ArrowUp) || (i.key_pressed(Key::Tab) && i.modifiers.shift),
                i.key_pressed(Key::ArrowLeft),
                i.key_pressed(Key::ArrowRight),
                i.key_pressed(Key::Space),
                i.key_pressed(Key::Enter),
                i.key_pressed(Key::Escape),
            )
        });
        let Some(d) = &mut self.print_dialog else {
            return;
        };
        let mut print = enter;
        if d.typing {
            if esc {
                d.typing = false;
                return;
            }
            if down || up {
                d.step_focus(if down { 1 } else { -1 });
            }
        } else {
            if esc {
                self.print_dialog = None;
                return;
            }
            if down {
                d.step_focus(1);
            } else if up {
                d.step_focus(-1);
            } else if left {
                d.step_value(-1);
            } else if right {
                d.step_value(1);
            } else if space {
                match d.focus {
                    Stop::Print => print = true,
                    _ => d.step_value(1),
                }
            }
        }
        if print {
            self.send_to_printer();
        }
    }

    /// `D`, the first time: arm the confirm and say what a second `D` would
    /// take away. Deliberately *not* phrased as an error — red is the button's
    /// color, because the button is the dangerous part.
    fn ask_delete(&mut self) {
        let name = dlv_doc::shown_name(&self.path());
        self.delete_confirm = Some(Instant::now());
        self.toasts.notify_confirm(
            format!("Delete {name} permanently? D again to confirm, Esc to keep it"),
            &[("Delete", ui::toast::ToastAction::Delete, true)],
            false,
        );
    }

    fn proceed_navigation(&mut self, offset: i32, now: Instant) {
        match offset {
            i32::MIN => self.jump(true, now),
            i32::MAX => self.jump(false, now),
            other => self.navigate(other, now, false),
        }
    }

    /// The two columns the `s` card is showing — the *formats* this file can
    /// become, then everything else a save can do — or `None` when it is not
    /// up.
    ///
    /// `s` is the only prefix in the table, and this asks for it by name
    /// rather than for "any pending sequence": a card that offered to explain
    /// every chord would be a card built for chords that do not exist.
    #[allow(clippy::type_complexity)] // two named groups, not a nest of meaning
    fn chord_rows(&self, now: Instant) -> Option<(Vec<(String, String)>, Vec<(String, String)>)> {
        if !self.has_file() {
            return None;
        }
        let started = self.pending_chords_at?;
        if now.saturating_duration_since(started) < ui::chords::DELAY {
            return None;
        }
        if self.pending_chords != [Chord::plain(egui::Key::S)] {
            return None;
        }
        let (formats, options): (Vec<_>, Vec<_>) = self
            .save_chords()
            .into_iter()
            .partition(|(_, cmd)| is_export_format(*cmd));
        let rows = |list: Vec<(egui::Key, Command)>| {
            list.into_iter()
                .map(|(key, cmd)| (Chord::plain(key).label(), self.chord_label(cmd)))
                .collect::<Vec<_>>()
        };
        let (formats, options) = (rows(formats), rows(options));
        (!formats.is_empty() || !options.is_empty()).then_some((formats, options))
    }

    /// What one chord is called on the card. A format says which format —
    /// **as this file spells it**, so `s w` reads "webm" on a clip and "webp"
    /// on a gif, lowercase like every other row — and everything else says
    /// what it does, in the fewest words that are still a sentence about the
    /// file rather than about the app.
    fn chord_label(&self, cmd: Command) -> String {
        if is_export_format(cmd) {
            return self.export_name(cmd).unwrap_or_default().to_string();
        }
        match cmd {
            Command::Save => "save a new version",
            Command::SaveFrame => "this frame",
            Command::ExportClipboard => "clipboard",
            Command::ExportRepeat => "repeat the last one",
            Command::ExportReveal => "save, then show it",
            _ => "",
        }
        .to_string()
    }

    /// Forget the sequence in progress, and the clock the modal is drawn off.
    fn clear_chords(&mut self) {
        self.pending_chords.clear();
        self.pending_chords_at = None;
    }

    /// **`Space`** — the second key in this application whose meaning is a
    /// question about what is on screen (`escape` is the first).
    ///
    /// The rule is one sentence: **it plays what plays, and changes how
    /// everything else is shown.** A clip, an audio file and a print have a
    /// clock, so the bar is the play key; a picture and a model have none, and
    /// the one thing about them that can be changed without editing them is
    /// how they are *displayed* — what shows through a transparent picture,
    /// and whether a model is showing its surface or its edges.
    ///
    /// A photograph has neither, and the key does nothing at all rather than
    /// explaining itself. That is the opposite of what `b` used to do here,
    /// and deliberately: `b` was pressed *to* cycle the background, so a
    /// silent refusal read as broken — the space bar is pressed to see what
    /// happens, and an application that answers "no" every time a thumb rests
    /// on it is worse than one that stays quiet.
    fn cycle_display(&mut self, input: &gesture::Input, held: bool) {
        if self.is_playable() {
            self.transport(Command::PlayPause, input.now, held);
            return;
        }
        let device = self.gpu().map(|(device, _, _)| device.clone());
        if let (Some(device), true) = (device, self.model.is_some()) {
            if let Some(said) = self.model.as_mut().and_then(|v| v.cycle_wireframe(&device)) {
                self.toasts.notify(said, false);
            }
            return;
        }
        if self.content_is_transparent() {
            self.bg = self.bg.next();
            self.toasts
                .notify(format!("Background: {}", self.bg.label()), false);
        }
    }

    /// Has `Space` got something to play?
    ///
    /// The **kind** rather than the controller, because a clip pressed on in
    /// the first few hundred milliseconds after the window appears has no
    /// controller yet — that is the whole reason `pending_transport` exists,
    /// and a Space that cycled a background in that window would be the same
    /// key doing two different things a heartbeat apart.
    ///
    /// An animation is on the list only while it is being annotated, which is
    /// the only time it *has* a Space (§6 M6 gives it no transport at all, and
    /// `transport` turns that press into the freeze that aims a mark). Outside
    /// edit mode a gif falls through to the display reading, where a
    /// transparent one has a background worth cycling.
    /// A file that has not been classified yet counts as playable, which is
    /// the same window `pending_transport` exists for: the most likely moment
    /// to hit the space bar is the first few hundred milliseconds after the
    /// window appears, and a bar that cycled a background then and played the
    /// clip a heartbeat later would be one key doing two things. The display
    /// reading has nothing to act on that early anyway — the transparency is
    /// unknown and there is no model yet.
    fn is_playable(&self) -> bool {
        matches!(
            self.view_kind(),
            None | Some(DocKind::Video) | Some(DocKind::Audio)
        ) || self.print_transport().is_some()
            || (self.edit_mode && self.anim.is_some())
    }

    /// The transport keys (§5, §7.3's ladder). Nothing here has any effect
    /// unless the controller has a file open: an animated still deliberately
    /// has no transport, and a photograph has nothing to play.
    fn transport(&mut self, cmd: Command, now: Instant, held: bool) {
        // §6 M6: an animated still has no transport — except that while it is
        // being annotated, `Space` freezes the frame under the pointer. It
        // does not change what is saved (an annotation is on every frame
        // either way); it is how you aim.
        if cmd == Command::PlayPause && self.edit_mode && self.anim.is_some() {
            if let Some(anim) = &mut self.anim {
                let frozen = anim.toggle_freeze(now);
                self.toasts.notify(
                    if frozen {
                        "Frozen for aiming — Space to resume"
                    } else {
                        "Looping"
                    }
                    .to_string(),
                    false,
                );
            }
            return;
        }
        // **A print takes the transport keys first** (the review's third item).
        // It is a whole second transport rather than a mode of the player's:
        // there is no controller, no audio and no decoded frame, and what the
        // clock advances is a *reveal*. The keys mean what §5 says they mean —
        // `k`/`Space` play, `j`/`l` shuttle the same doubling ladder, `[`/`]`
        // the ends, `,`/`.` one command — and the two that have a print's own
        // reading are written out below.
        if self.print_transport().is_some() {
            self.print_transport_key(cmd, now, held);
            return;
        }
        // `[` / `]` walk the *marks* — the in and out points and both edges of
        // every cut, with the file's own ends always in the list. Before
        // anything is marked that is exactly what they did before (start and
        // end); once a clip is being cut it is what an edge key is for
        // everywhere else, which is to land on the thing you are editing.
        if matches!(cmd, Command::PrevEdge | Command::NextEdge) {
            if let Some((info, at)) = self.edit_clip() {
                let doc = self.edit.as_ref().map(|s| &s.doc);
                let edges = dlv_doc::trim::edges(
                    info.duration_us,
                    doc.and_then(|d| d.trim),
                    doc.map(|d| d.cuts.as_slice()).unwrap_or(&[]),
                );
                let forward = cmd == Command::NextEdge;
                if let Some(to) = dlv_doc::trim::next_edge(&edges, at, forward) {
                    if let Some(player) = &mut self.player {
                        player.note_activity(now);
                        // The out point and the file's end are both *edges*
                        // rather than frames: landing exactly on one shows
                        // nothing, so the playhead stops a frame inside.
                        let last = edges.last().copied().unwrap_or(0);
                        player.seek_to(if to >= last { (to - 40_000).max(0) } else { to });
                    }
                    return;
                }
                // Nothing further that way: stay where we are rather than
                // silently jumping to the end of the file.
                return;
            }
            // **In view mode the edges are the chapters**, with the file's own
            // two ends always in the list — so an unchaptered file is exactly
            // the start/end pair `seek_edge` used to jump between, and a
            // chaptered one walks its chapters instead. `[` follows the
            // prev-track convention: past the first couple of seconds it
            // restarts the chapter you are in rather than leaving it.
            let chapters = self.view_chapters();
            if !chapters.is_empty() {
                if let Some(player) = self.player.as_mut().filter(|p| p.kind().is_some()) {
                    let at = player.position_us();
                    let duration = player.state().duration_us;
                    let edges = crate::chapters::edges(duration, &chapters);
                    let forward = cmd == Command::NextEdge;
                    if let Some(to) = crate::chapters::seek_target(&edges, at, forward) {
                        player.note_activity(now);
                        // The file's end is an *edge* rather than a frame:
                        // landing on it shows nothing, so stop a frame inside.
                        let last = edges.last().copied().unwrap_or(0);
                        player.seek_to(if to >= last { (to - 40_000).max(0) } else { to });
                    }
                    return;
                }
            }
        }
        let Some(player) = self.player.as_mut().filter(|p| p.kind().is_some()) else {
            // The controller does not exist yet: this is a temporal file that
            // is still being opened. §4.1 defers cpal init until something
            // plays, which is exactly what makes this window exist — and the
            // window lands on the most likely moment to press a transport key,
            // the first few hundred milliseconds after the window appears. A
            // quick-look viewer that swallows the space bar you hit on launch
            // is a quick-look viewer that looks broken, so hold the key and
            // replay it when the controller arrives.
            self.pending_transport = Some((cmd, held, self.path(), now));
            return;
        };
        match cmd {
            Command::PlayPause => player.play_pause(now),
            Command::ShuttleReverse => player.shuttle(-1.0, held, now),
            Command::ShuttleForward => player.shuttle(1.0, held, now),
            Command::SkipBack => player.skip(-crate::playback::SKIP_US, now),
            Command::SkipForward => player.skip(crate::playback::SKIP_US, now),
            Command::PrevEdge => player.seek_edge(false, now),
            Command::NextEdge => player.seek_edge(true, now),
            Command::StepBack => player.step(-1, now),
            Command::StepForward => player.step(1, now),
            Command::Mute => {
                let muted = player.toggle_mute(now);
                self.toasts
                    .notify(if muted { "Muted" } else { "Unmuted" }.to_string(), false);
            }
            Command::VolumeUp | Command::VolumeDown => {
                let step = if cmd == Command::VolumeUp {
                    crate::playback::VOLUME_STEP
                } else {
                    -crate::playback::VOLUME_STEP
                };
                let v = player.nudge_volume(step, now);
                let pct = (v * 100.0).round() as i32;
                self.toasts.notify(format!("Volume {pct}%"), false);
            }
            _ => {}
        }
    }

    /// One transport key on a G-code print (the review's third item).
    ///
    /// **Two of them read differently, and both for the same reason: a print's
    /// coarse unit is a layer, not a second.** `J`/`L` are a clip's ±10 s and
    /// are a print's ±10 layers, and `PgUp`/`PgDn` — which are ten *files* on
    /// anything else and a *page* on a PDF — are one layer here, which is the
    /// same key doing the same job on the other file in this application with a
    /// stack of numbered things in it. Both are reported in a toast, because a
    /// layer number is the fact a person is looking for and the picture alone
    /// cannot say "47".
    fn print_transport_key(&mut self, cmd: Command, now: Instant, held: bool) {
        let toast = {
            let Some(print) = self.print_transport_mut() else {
                return;
            };
            match cmd {
                Command::PlayPause => print.play_pause(now),
                Command::ShuttleReverse => {
                    print.shuttle(-1.0, held, now);
                    None
                }
                Command::ShuttleForward => {
                    print.shuttle(1.0, held, now);
                    None
                }
                Command::SkipBack | Command::SkipForward => {
                    let dir = if cmd == Command::SkipForward { 1 } else { -1 };
                    let layer = print.step_layer(dir * crate::print::SKIP_LAYERS, now);
                    Some(format!("Layer {} of {}", layer + 1, print.layer_count()))
                }
                Command::PrevEdge => {
                    print.seek_edge(false, now);
                    None
                }
                Command::NextEdge => {
                    print.seek_edge(true, now);
                    None
                }
                Command::StepBack => {
                    print.step(false, now);
                    None
                }
                Command::StepForward => {
                    print.step(true, now);
                    None
                }
                // A print is silent, and a key that would change a volume it
                // does not have says so rather than doing nothing.
                Command::Mute | Command::VolumeUp | Command::VolumeDown => {
                    Some("A print makes no sound".to_string())
                }
                _ => None,
            }
        };
        self.log_print(cmd);
        if let Some(text) = toast {
            self.toasts.notify(text, false);
        }
    }

    /// Where a transport key left the print, in the log.
    ///
    /// Logged for the same reason `vector-page` is (§8): a driven run has to be
    /// able to say *which* key landed where, and a picture of a toolpath
    /// half-drawn cannot be read back into a command number.
    fn log_print(&self, cmd: Command) {
        let Some(print) = self.print_transport() else {
            return;
        };
        log::info!(
            // The **rate** is on the line as of 2026-08-08: the shuttle ladder
            // is a piece of state a picture of a toolpath cannot show at all,
            // and "`l` after a `k` plays at 1× again" is a sentence a driven
            // run has to be able to check rather than watch.
            "t+{:>6.1}ms  print  {}  {} / {}  layer {}/{}  {}  {}×",
            crate::since_start_ms(),
            cmd.name(),
            ui::transport::timecode(print.position_us()),
            ui::transport::timecode(print.state().duration_us),
            print.layer() + 1,
            print.layer_count(),
            if print.is_playing() {
                "playing"
            } else {
                "paused"
            },
            print.state().rate
        );
    }

    /// `↑` / `↓` — two readings of one key, decided by which mode is on.
    ///
    /// In preview mode it is **how loud this room is**: a listening level that
    /// belongs to the session and is forgotten with it. In edit mode it is the
    /// clip's **own gain**, an edit like any other — undoable, dirtying, and
    /// written into the file that comes out. The preview plays it back either
    /// way, so the two never disagree about what you are hearing.
    fn volume_or_gain(&mut self, up: bool, now: Instant, held: bool) {
        let editing = self.edit_mode
            && self.edit.as_ref().is_some_and(|s| {
                matches!(
                    s.media,
                    crate::edit::Media::Video | crate::edit::Media::Audio
                )
            });
        if !editing {
            let cmd = if up {
                Command::VolumeUp
            } else {
                Command::VolumeDown
            };
            self.transport(cmd, now, held);
            return;
        }
        let Some(state) = &mut self.edit else { return };
        // Key repeat coalesces into the step it started: holding `↑` is one
        // gain change, not thirty undo steps.
        if !held {
            state.checkpoint();
        } else {
            state.saved = false;
        }
        let step = if up { GAIN_STEP } else { -GAIN_STEP };
        state.doc.gain_db = (state.doc.gain_db + step).clamp(GAIN_MIN, GAIN_MAX);
        let db = state.doc.gain_db;
        self.toasts.notify(
            if db == 0.0 {
                "Gain 0.0 dB (source)".to_string()
            } else {
                format!("Gain {db:+.1} dB")
            },
            false,
        );
    }

    // ── The right-click menu (`ui::menu`) ──────────────────────────────────

    /// What the menu offers, for whatever is on screen right now.
    ///
    /// Two lists, because there are two modes and they want opposite things.
    /// **Preview** is about the picture and the file: the way in to edit mode,
    /// the view controls, and the four things you do to a file you are looking
    /// at. **Edit** is about the marks: the way back out, every tool this
    /// document actually has, and what can be done to the selection — which is
    /// the one part that changes as you work, since "delete" with nothing
    /// selected is a row that would do nothing.
    fn context_menu(&self, at: egui::Pos2) -> ui::menu::Menu {
        use ui::menu::Row;
        let mut rows: Vec<Row> = Vec::new();
        let has_transport = self.has_transport();

        if self.edit_mode {
            rows.push(Row::Cmd(Command::ToggleEdit, "Back to preview".into()));
            rows.push(Row::Separator);
            if let Some(state) = &self.edit {
                // The toolbar's own list, so the menu cannot offer a tool the
                // strip does not have — a clip has no arrow, and audio has no
                // tools at all.
                let mut tools = Vec::new();
                for tool in state.media.toolbar(state.shape) {
                    tools.push(tool);
                    // The strip's one shape slot wears whichever of them you
                    // used last; the rest are only reachable by holding it or
                    // by their own keys. They go **here**, right after the
                    // slot they belong to — a list where "ellipse" turns up
                    // four rows below "box" reads as two unrelated groups.
                    if Some(tool) == state.media.shape_slot().map(|_| state.shape) {
                        tools.extend(
                            state
                                .media
                                .shapes()
                                .into_iter()
                                .filter(|t| *t != state.shape),
                        );
                    }
                }
                for tool in tools {
                    let label = match tool {
                        Tool::Pan => "Select / pan".to_string(),
                        other => {
                            let mut l = other.label().to_string();
                            l[..1].make_ascii_uppercase();
                            l
                        }
                    };
                    let cmd = tool_command(tool);
                    if state.tool == tool && !state.grade_open {
                        rows.push(Row::Active(cmd, label));
                    } else {
                        rows.push(Row::Cmd(cmd, label));
                    }
                    // The signature slot's list is signatures, and the last row
                    // of it is always the way to make another — the menu offers
                    // the same thing in the same place, right under the tool it
                    // belongs to.
                    if tool == Tool::Signature {
                        rows.push(Row::Cmd(
                            Command::AdoptSignature,
                            ui::editbar::ADOPT_ROW.to_string(),
                        ));
                    }
                }
                rows.push(Row::Separator);
                // The same rule the toolbar follows: a document has no grade,
                // so the menu does not offer one either. Two surfaces
                // disagreeing about which controls exist is worse than either
                // answer.
                if state.media.has_grade() {
                    if state.grade_open {
                        rows.push(Row::Active(Command::GradePanel, "Grade panel".into()));
                    } else {
                        rows.push(Row::Cmd(Command::GradePanel, "Grade panel".into()));
                    }
                }
                if !state.selected.is_empty() {
                    let label = match state.selected.len() {
                        1 => "Delete annotation".to_string(),
                        n => format!("Delete {n} annotations"),
                    };
                    rows.push(Row::Cmd(Command::DeleteAnnot, label));
                }
                if state.history.can_undo() {
                    rows.push(Row::Cmd(Command::Undo, "Undo".into()));
                }
                if state.history.can_redo() {
                    rows.push(Row::Cmd(Command::Redo, "Redo".into()));
                }
                // With the crop tool in hand the command is the tool's reset
                // (`reset_crop`), and the row says so.
                if state.crop.is_some() {
                    rows.push(Row::Cmd(Command::ResetEdits, "Reset the crop".into()));
                } else if !state.doc.is_clean() {
                    rows.push(Row::Cmd(Command::ResetEdits, "Reset all edits".into()));
                }
                rows.push(Row::Separator);
                rows.push(Row::Cmd(Command::Save, "Save a new version".into()));
                rows.push(Row::Cmd(Command::SaveAs, "Save as…".into()));
                // Beside Save as, and only where `Ctrl`+`p` would open the
                // card: a row that answers with "nothing to print" is the menu
                // offering something it does not have.
                if self.print_refusal().is_none() {
                    rows.push(Row::Cmd(Command::Print, "Print…".into()));
                }
            }
        } else {
            rows.push(Row::Cmd(Command::ToggleEdit, "Edit…".into()));
            rows.push(Row::Separator);
            if has_transport {
                let playing = self.player.as_ref().is_some_and(|p| p.is_playing());
                rows.push(Row::Cmd(
                    Command::PlayPause,
                    if playing { "Pause" } else { "Play" }.into(),
                ));
            }
            rows.push(Row::Cmd(Command::ZoomIn, "Zoom in".into()));
            rows.push(Row::Cmd(Command::ZoomOut, "Zoom out".into()));
            // A tick on "fit" is the answer to "am I zoomed", which is the one
            // thing about the view you cannot always tell by looking.
            if self.gestures.is_zoomed() {
                rows.push(Row::Cmd(Command::ZoomFit, "Fit to window".into()));
            } else {
                rows.push(Row::Active(Command::ZoomFit, "Fit to window".into()));
            }
            rows.push(Row::Cmd(Command::Fullscreen, "Fullscreen".into()));
            if self.info_open {
                rows.push(Row::Active(Command::ToggleInfo, "Info bar".into()));
            } else {
                rows.push(Row::Cmd(Command::ToggleInfo, "Info bar".into()));
            }
            // Right under the bar it is the long form of, so the two read as
            // one choice about how much you want told rather than as two
            // unrelated toggles.
            if self.details_open {
                rows.push(Row::Active(Command::ToggleDetails, "All details".into()));
            } else {
                rows.push(Row::Cmd(Command::ToggleDetails, "All details".into()));
            }
            rows.push(Row::Separator);
            // A PDF's text: the selection's copy while there is one, and find.
            if self.reading_pdf() {
                if self.selected_text().is_some() {
                    rows.push(Row::Cmd(Command::CopyText, "Copy text".into()));
                }
                rows.push(Row::Cmd(Command::Find, "Find…".into()));
                rows.push(Row::Separator);
            }
            // Only when there is a picture to put on the clipboard: the key
            // falls back to copying the path, but a *row* saying "copy image"
            // that copies a path instead is the menu lying about itself.
            if self.library.still(&self.path()).is_some() {
                rows.push(Row::Cmd(Command::CopyImage, "Copy image".into()));
            }
            rows.push(Row::Cmd(Command::CopyPath, "Copy file path".into()));
            rows.push(Row::Cmd(Command::Rename, "Rename…".into()));
            rows.push(Row::Cmd(Command::Trash, "Move to trash".into()));
            rows.push(Row::Separator);
            rows.push(Row::Cmd(Command::OpenFile, "Open a file…".into()));
            rows.push(Row::Cmd(Command::Help, "Keyboard shortcuts".into()));
            rows.push(Row::Cmd(Command::Quit, "Quit".into()));
        }
        // The rules are written unconditionally above and the rows around them
        // are not — an audio file has no tools, a clean edit has nothing to
        // reset — so a group can come out empty and leave two rules touching.
        // Tidied here rather than guarded at each push: one rule about what a
        // separator means beats a dozen conditions that have to agree.
        let mut tidy: Vec<Row> = Vec::with_capacity(rows.len());
        for row in rows {
            let doubled =
                matches!(row, Row::Separator) && matches!(tidy.last(), None | Some(Row::Separator));
            if !doubled {
                tidy.push(row);
            }
        }
        while matches!(tidy.last(), Some(Row::Separator)) {
            tidy.pop();
        }
        ui::menu::Menu::new(at, tidy)
    }

    /// The menu's share of the pointer. Returns the command a click chose, if
    /// one did.
    ///
    /// The menu is **modal for the pointer**: while it is up nothing under it
    /// sees a click, for the reason the help sheet does not — a press meant
    /// for a menu row that also seeks the video, picks a tool or starts a pan
    /// is the app acting on a window nobody is looking at.
    fn menu_pointer(&mut self, area: egui::Rect, input: &gesture::Input) -> Option<Command> {
        // Taken out of `self` for the duration: the layout wants the keymap
        // and the menu at once, and both live here.
        let mut menu = self.menu.take()?;
        let painter = match &self.gfx {
            Some(g) => g.egui_ctx.layer_painter(egui::LayerId::background()),
            None => {
                self.menu = Some(menu);
                return None;
            }
        };
        let pos = input.pointer.map(|p| area.center() + egui::vec2(p.x, p.y));
        let layout = ui::menu::layout(&painter, area, &menu, &self.keymap);
        let over = pos.and_then(|p| ui::menu::hit(&layout, p));
        menu.hot = over;
        self.cursor = Some(match over {
            Some(_) => egui::CursorIcon::PointingHand,
            None => egui::CursorIcon::Default,
        });
        if input.pointer_pressed {
            match over {
                Some(i) => menu.pressed = Some(i),
                // Clicking off a menu dismisses it — the thing every menu
                // does, and the reason none of them needs a close button. The
                // press is spent on the dismissal, so the release that follows
                // cannot also press whatever was under it.
                None => {
                    self.swallow_press = true;
                    return None;
                }
            }
        }
        if input.pointer_released {
            let pressed = menu.pressed.take();
            if over.is_some() && over == pressed {
                return menu.rows[over?].cmd();
            }
        }
        // Last, so the fades see this frame's hover and this frame's press.
        menu.tick(pos, input.now);
        self.menu = Some(menu);
        None
    }

    /// §5's layered Esc: whatever is most "on top" goes away first, and only a
    /// plain view quits.
    fn escape(&mut self, input: &gesture::Input) {
        // The outermost thing on screen, so the first thing Esc puts away.
        if self.menu.take().is_some() {
            return;
        }
        // A text selection, then the find card: the two lightest things on a
        // PDF, and neither may be stepped past to close the window.
        if self.page_text.select.selection.is_some() {
            self.page_text.select.clear();
            return;
        }
        if self.find.is_some() {
            self.close_find();
            return;
        }
        if self.rename.take().is_some() {
            return;
        }
        // A combo's list is a menu by another name, and Esc puts a menu away
        // without choosing anything from it — including the rows of a
        // multi-select list box, which are the one thing in it that could
        // otherwise have been kept. (Its sibling, the field editor,
        // is not a rung: it takes the keyboard whole while it is open and
        // answers Esc itself — `draw_field_editor`.)
        if self.field_choices.is_some() {
            self.close_choices(false);
            return;
        }
        // A question that is waiting for an answer outranks everything: Esc
        // means "never mind, stay here", not "discard my work".
        if self.nav_confirm.take().is_some() {
            self.toasts.clear();
            return;
        }
        // …and "never mind, keep the file" for an armed permanent delete.
        if self.delete_confirm.take().is_some() {
            self.toasts.clear();
            return;
        }
        // A save that is still running outranks the rest of the ladder while
        // it lasts. It is the most transient thing on screen and the one with
        // a clock attached — a clip export is minutes — and its own toast says
        // this is the key, so the rung cannot be a surprise. Everything below
        // is exactly one press further away for exactly as long as the encode
        // takes.
        if self.cancel_saves() {
            return;
        }
        if self.saveas.take().is_some() {
            return;
        }
        if self.print_dialog.take().is_some() {
            return;
        }
        if self.help.open {
            self.help.close();
            return;
        }
        // Innermost edit thing first (a text field, a live drag, the crop
        // rectangle, the grade panel), then edit mode itself (§5's layering).
        if self.edit_mode {
            // The armed pipette is the innermost thing of all: one click
            // from moving two sliders.
            if std::mem::take(&mut self.picking_white) {
                return;
            }
            // A latched compare is a way of looking at the panel's work, so
            // it goes before the panel does.
            if self.grade_shown() && self.grade_panel.unlatch_compare() {
                return;
            }
            if self.edit.as_mut().is_some_and(EditState::cancel) {
                // Whatever was canceled may have been the thing a sticky
                // toast was describing (the half-typed cut is the one that
                // matters). A message about a state that no longer exists is
                // worse than no message, and it would never leave on its own.
                self.toasts.clear_sticky();
                return;
            }
            self.leave_edit();
            return;
        }
        if self.toasts.is_showing() {
            self.toasts.clear();
            return;
        }
        if self.gestures.is_zoomed() {
            self.gestures.command(Command::ZoomFit, input);
            return;
        }
        // The two info surfaces, outermost first: the panel is a card *over*
        // the picture and the bar is chrome along its edge, so one Esc takes
        // the card and the next takes the strip.
        if self.details_open {
            self.details_open = false;
            return;
        }
        if self.info_open {
            self.info_open = false;
            return;
        }
        self.request_quit();
    }

    fn toggle_fullscreen(&mut self) {
        let Some(gfx) = &self.gfx else { return };
        let now_full = gfx.window.fullscreen().is_some();
        gfx.window.set_fullscreen(if now_full {
            None
        } else {
            Some(winit::window::Fullscreen::Borderless(None))
        });
    }

    /// `y` — image data for stills, the path for everything else (§5).
    fn copy_image(&mut self) {
        let path = self.path();
        let Some(frame) = self.library.still(&path).cloned() else {
            // Nothing decoded (a video, a PDF, a failed decode): the path is
            // the useful thing to have on the clipboard.
            self.copy_path();
            return;
        };
        // The file's own tag, and the edit's rotation if there is one (§6 M15).
        // `y` is the *file* on the clipboard — the annotations and the crop are
        // `export-clipboard`'s job, one letter along — but a picture pasted the
        // wrong way up is not the file, it is a bug, so this one edit rides
        // along. It costs nothing when there is no session: `Normal` composes
        // away and `encode_png` takes the same early out it always did.
        let orientation = frame.orientation.then(self.user_orient());
        if self.copying {
            return;
        }
        self.copying = true;
        // Encode and pipe on a thread: a PNG of a large photograph is tens of
        // milliseconds and `wl-copy`'s handshake is more (`copy_async`).
        fileops::copy_async(
            false,
            self.library.sender(),
            self.library.waker_handle(),
            move || fileops::encode_png(frame.width, frame.height, &frame.rgba, orientation),
        );
    }

    /// Enter in a stdin screenshot session: the edited picture onto the
    /// clipboard, then quit — annotate, Enter, paste. Inert outside that
    /// session, and inert until the picture has decoded. `spawn_wl_copy`
    /// waits for wl-copy's foreground fork to exit, so the clipboard is
    /// serving the data before the window closes.
    fn copy_quit(&mut self) {
        // Enter on a protected PDF's error view asks for the password again.
        if self.reopen_password() {
            return;
        }
        if self.screenshot.is_none() {
            return;
        }
        let path = self.path();
        let Some(frame) = self.library.still(&path).cloned() else {
            return;
        };
        let edit = self
            .edit
            .as_ref()
            .map(|s| s.doc.clone())
            .unwrap_or_default();
        if self.copying {
            return;
        }
        self.copying = true;
        // Bake, encode and pipe on a thread; the window closes when
        // `Msg::Clipboard { quit: true }` comes back, which is *after*
        // `spawn_wl_copy` has seen wl-copy's foreground fork exit — so the
        // clipboard is serving the data before there is no window.
        fileops::copy_async(
            true,
            self.library.sender(),
            self.library.waker_handle(),
            move || {
                dlv_doc::save::bake_source(
                    frame.width,
                    frame.height,
                    frame.source(),
                    frame.orientation,
                    &edit,
                )
                .map_err(|e| e.to_string())
                .and_then(|baked| {
                    fileops::encode_png(
                        baked.width,
                        baked.height,
                        &baked.rgba,
                        dlv_doc::Orientation::Normal,
                    )
                })
            },
        );
    }

    fn copy_path(&mut self) {
        let path = self.path();
        let text = path.to_string_lossy().into_owned();
        let result = fileops::copy_text(&text);
        let message = if result.is_error() {
            result.message().to_string()
        } else {
            "Copied path".to_string()
        };
        self.toasts.notify(message, result.is_error());
    }

    /// `d` — trash the file, optimistically.
    ///
    /// `gio trash` is two process spawns and a wait on each, which used to
    /// happen right here: the picture stayed put for both of them and then
    /// everything moved at once. The view acts *first* now and the toast goes up
    /// with it; `Msg::Trashed` fills in the undo's URI when `gio` reports it, and
    /// puts the file back if `gio` refused.
    ///
    /// The fence stays on this thread. A destructive operation must be refused
    /// before the view pretends it happened — `require_path` is the last gate
    /// before a subprocess that deletes things, and an optimistic UI must not be
    /// what runs first.
    fn trash(&mut self, now: Instant) {
        if let Some(path) = self.trash_in_view(now) {
            fileops::trash_async(path, self.library.sender(), self.library.waker_handle());
        }
    }

    /// The view's half of [`Self::trash`]: everything but `gio`. The path to
    /// hand to it, or `None` when the fence refused.
    fn trash_in_view(&mut self, now: Instant) -> Option<PathBuf> {
        let path = self.path();
        if let Err(e) = fileops::require_path(&path) {
            log::warn!("trash {}: {e}", path.display());
            self.toasts.notify(format!("Trash failed: {e}"), true);
            return None;
        }
        let name = dlv_doc::shown_name(&path);
        self.library.forget(&path);
        self.forget_meta(&path);
        // The file's edits are set aside, not dropped, until the trash says
        // the file is gone: a trash that fails brings both back.
        // Its store entry is written first, as on any departure.
        if self.edit.as_ref().is_some_and(|s| s.path == path) {
            self.store_close();
            if let Some(state) = self.edit.take() {
                self.trashing.push(state);
            }
        }
        self.trashed_at.retain(|(p, _)| p != &path);
        if self.trashed_at.len() >= TRASHED_AT_KEPT {
            self.trashed_at.remove(0);
        }
        self.trashed_at.push((path.clone(), self.siblings.index()));
        self.siblings.remove_current();
        // Emptying the folder used to quit, which took the undo with
        // it: the one moment you most want "put that back" is the
        // moment the window closed. It lands on the blank state
        // instead — the toast survives, `u` still works, and `o` is
        // right there if it does not.
        self.after_file_change(None, now);
        self.toasts.notify_undoable(
            format!("Trashed {name}"),
            ui::toast::Undoable::Trash(fileops::Trashed::pending(path.clone())),
        );
        Some(path)
    }

    /// `D` — delete the file outright. Same bookkeeping as [`Self::trash`],
    /// minus the one thing that makes trashing safe: there is no undo toast,
    /// because there is nothing to undo it with.
    fn delete(&mut self, now: Instant) {
        let path = self.path();
        match fileops::delete(&path) {
            Ok(()) => {
                let name = dlv_doc::shown_name(&path);
                self.library.forget(&path);
                self.forget_meta(&path);
                self.siblings.remove_current();
                self.after_file_change(None, now);
                self.toasts
                    .notify(format!("Deleted {name} — permanently"), false);
            }
            Err(e) => {
                log::warn!("delete {}: {e}", path.display());
                self.toasts.notify(format!("Delete failed: {e}"), true);
            }
        }
    }

    /// `o` — ask the desktop for a file (`dbus.rs`).
    ///
    /// The dialog is another process's window and it blocks for as long as
    /// someone is looking at it, so nothing here waits for it: the request
    /// goes to a thread and `poll_workers` picks the answer up. The viewer
    /// stays completely live in the meantime — you can go on arrowing through
    /// the folder you are in while the chooser is open.
    fn open_picker(&mut self) {
        if self.picker.is_some() {
            // A second `o` on a chooser that is already up would be a second
            // chooser, and the first one would still be there to answer.
            return;
        }
        // The chooser replaces nothing, so it is neither asked about nor
        // held: the leave guard decides once a file has been chosen
        // (`open_path`).
        let waker = self.library.waker_handle();
        self.picker = Some(fileops::pick_file(std::sync::Arc::new(move || {
            if let Some(w) = waker.get() {
                w();
            }
        })));
    }

    /// A file the chooser handed back: open it, and take its folder with it so
    /// `←`/`→` walk the new directory rather than the one we arrived in.
    fn open_path(&mut self, path: PathBuf, now: Instant) {
        let live = dv_media::is_stream_url(&path);
        if !live && !path.exists() {
            self.toasts
                .notify(format!("{} does not exist", path.display()), true);
            return;
        }
        // A stream URL has no canonical form; it is opened as it was given.
        let path = if live {
            path
        } else {
            path.canonicalize().unwrap_or(path)
        };
        if Some(path.as_path()) == self.siblings.current() {
            return;
        }
        // Opening it replaces the session: unsaved edits are asked about and
        // a running save of them is waited for, as on any departure.
        if self.guard_departure(Leaving::Open(path.clone())) {
            return;
        }
        // Re-decoded rather than trusted: the chooser may well have been used
        // to point at a file this session has already seen and since written.
        self.library.forget(&path);
        self.forget_meta(&path);
        // The chooser's folder is a folder nothing has listed, and it can be a
        // large one: same treatment as launch, one file now and the listing when
        // the worker has it.
        self.siblings = Siblings::single(&path);
        self.library.scan(&path, self.siblings.changes());
        self.after_file_change(None, now);
    }

    /// Select a trashed file again, back where it was taken out of a list
    /// whose order came with it, or where its name sorts in a folder listing.
    fn put_back(&mut self, path: &Path) {
        let at = self.trashed_at.iter().position(|(p, _)| p == path);
        match at.map(|i| self.trashed_at.remove(i)) {
            Some((_, at)) => self.siblings.restore(path, at),
            None => self.siblings.insert(path),
        }
    }

    fn undo(&mut self) {
        let Some(undoable) = self.toasts.take_undo() else {
            return;
        };
        match undoable {
            ui::toast::Undoable::Trash(t) => {
                // Nothing moves until `gio` says it moved (`untrash_async` says
                // why this half is not optimistic).
                self.toasts.notify("Restoring…", false);
                fileops::untrash_async(t, self.library.sender(), self.library.waker_handle());
            }
        }
    }

    fn commit_rename(&mut self, new_name: String) {
        // The path the field was opened on, not the current one: a background
        // event must not be able to redirect a rename someone already typed.
        let Some(path) = self.rename.as_ref().map(|r| r.original.clone()) else {
            return;
        };
        match fileops::rename(&path, &new_name) {
            Ok(target) => {
                self.rename = None;
                self.library.forget(&path);
                self.forget_meta(&path);
                // Two edits to the list in hand, not a rescan: the only entry
                // that changed is the one whose new name was just typed.
                self.siblings.replace_current(&target);
                self.after_file_change(None, Instant::now());
                self.toasts.notify(format!("Renamed to {new_name}"), false);
            }
            Err(e) => {
                if let Some(r) = &mut self.rename {
                    r.error = Some(e);
                }
            }
        }
    }

    /// Watch the zoom, and show the readout when the *user* moved it.
    ///
    /// Called once a frame with the gesture machine already ticked, so a wheel
    /// notch, a pinch, a double-tap and a key's animation all arrive here the
    /// same way — one place that knows the percentage, rather than a call at
    /// each of the paths that can change it.
    fn track_zoom(&mut self, input: &gesture::Input) {
        // A model's zoom is the camera's dolly (§6 M11), which is not a
        // percentage of anything, and an empty window has nothing to be one of.
        if self.is_model_view() || !self.has_file() {
            self.zoom_readout = None;
            self.zoom_shown_at = None;
            return;
        }
        let fitted = gesture::fit_size(input.content, input.viewport);
        if fitted.x <= 0.0 {
            return;
        }
        // The view's scale is relative to the fit, and the readout is of the
        // *source* pixels — the same conversion `1`/`2` make.
        let fit_scale = fitted.x / input.content.x.max(1.0);
        let percent = (self.gestures.view().scale * fit_scale * 100.0)
            .round()
            .max(1.0) as u32;
        let previous = self.zoom_readout.replace((percent, fit_scale));
        // A new fit scale re-baselines in silence: the opening fit, a crop being
        // dragged out, a resize. Those move the number without anyone having
        // asked it a question, and the answer would be noise.
        if let Some((was, was_fit)) = previous {
            if (was_fit - fit_scale).abs() < 1e-4 && was != percent {
                self.zoom_shown_at = Some(input.now);
            }
        }
    }

    /// A zoom command answers even when it changes nothing: `2` pressed at 200%
    /// asked what the level is, and "nothing happened" is not the answer.
    fn show_zoom(&mut self, now: Instant) {
        if self.zoom_readout.is_some() {
            self.zoom_shown_at = Some(now);
        }
    }

    // ── Input ──────────────────────────────────────────────────────────────

    /// Read egui's input into the gesture layer's own shape (§4.3 builds on
    /// egui's input layer, not on raw winit).
    fn gather_input(&self, ctx: &egui::Context, area: egui::Rect) -> gesture::Input {
        let content = self
            .baked_still()
            .filter(|_| !self.edit_mode && !self.bypass)
            .or(self.image.as_ref())
            .map(Texture::display_size)
            // A vector document knows its shape before it has any pixels, and
            // the gesture layer wants the real page aspect from the first frame
            // — not the placeholder's, and not 1×1.
            .or_else(|| {
                self.vector.as_ref().map(|v| {
                    let (w, h) = v.nominal();
                    Vec2::new(w as f32, h as f32)
                })
            })
            .or_else(|| self.placeholder.as_ref().map(Texture::display_size))
            .unwrap_or(Vec2::new(1.0, 1.0));
        // An applied crop *is* the content as far as fit, zoom and the pan
        // clamp are concerned — which is the whole reason the crop preview
        // needs no special case in the gesture layer.
        let content = match self.preview_crop_px() {
            Some(crop) => Vec2::new(crop.width(), crop.height()),
            None => content,
        };
        let center = area.center();
        ctx.input(|i| {
            let mut wheel = Vec::new();
            for event in &i.events {
                if let egui::Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } = event
                {
                    let unit = match unit {
                        egui::MouseWheelUnit::Point => WheelUnit::Point,
                        egui::MouseWheelUnit::Line => WheelUnit::Line,
                        egui::MouseWheelUnit::Page => WheelUnit::Page,
                    };
                    // egui's wheel sign is winit's (positive = scroll up); the
                    // gesture physics keeps the Carousel's DOM convention
                    // (positive deltaY = scroll down), so the delta flips here
                    // and nowhere else.
                    wheel.push((unit, Vec2::new(-delta.x, -delta.y), modifiers.command));
                }
            }
            gesture::Input {
                viewport: Vec2::new(area.width(), area.height()),
                touch: i.any_touches(),
                content,
                pointer: i
                    .pointer
                    .latest_pos()
                    .map(|p| Vec2::new(p.x - center.x, p.y - center.y)),
                pointer_down: i.pointer.primary_down(),
                pointer_pressed: i.pointer.primary_pressed(),
                pointer_released: i.pointer.primary_released(),
                pointer_double: i
                    .pointer
                    .button_double_clicked(egui::PointerButton::Primary),
                shift: i.modifiers.shift,
                secondary_pressed: i.pointer.button_pressed(egui::PointerButton::Secondary),
                secondary_down: i.pointer.button_down(egui::PointerButton::Secondary),
                secondary_released: i.pointer.button_released(egui::PointerButton::Secondary),
                middle_down: i.pointer.button_down(egui::PointerButton::Middle),
                pointer_delta: Vec2::new(i.pointer.delta().x, i.pointer.delta().y),
                // egui reports points per second; the Carousel's momentum
                // constant is in points per millisecond.
                velocity: Vec2::new(
                    i.pointer.velocity().x / 1000.0,
                    i.pointer.velocity().y / 1000.0,
                ),
                ctrl: i.modifiers.command,
                wheel,
                zoom_delta: i.zoom_delta(),
                now: Instant::now(),
            }
        })
    }

    /// Turn key presses into commands through the keymap (§5). Returns the
    /// commands to run, in order.
    /// The grade panel's number field: what can be part of a number types,
    /// `Backspace` takes one back, `Enter` lands it and `Esc` leaves the
    /// slider as it was.
    fn route_grade_typing(&mut self, ctx: &egui::Context) {
        let events = ctx.input(|i| i.events.clone());
        for event in events {
            match event {
                egui::Event::Text(text) => self.grade_panel.type_text(&text),
                egui::Event::Key {
                    key, pressed: true, ..
                } => match key {
                    egui::Key::Backspace => self.grade_panel.backspace(),
                    egui::Key::Enter => {
                        if let Some(state) = &mut self.edit {
                            self.grade_panel.commit_typing(state);
                        }
                        return;
                    }
                    egui::Key::Escape => {
                        self.grade_panel.cancel_typing();
                        return;
                    }
                    _ => {}
                },
                _ => {}
            }
        }
    }

    /// The help sheet's own keyboard: type to filter, arrows and the wheel to
    /// scroll, Esc to leave. `?` still closes it while nothing has been typed,
    /// because that is the key that opened it and the hand is still on it.
    fn route_help(&mut self, ctx: &egui::Context) {
        /// One arrow press, in points. A row is 21 — three of them is a
        /// comfortable step and still leaves context on screen.
        const STEP: f32 = 63.0;
        let (events, wheel) = ctx.input(|i| (i.events.clone(), i.smooth_scroll_delta.y));
        for event in events {
            match event {
                egui::Event::Key {
                    key, pressed: true, ..
                } => match key {
                    egui::Key::Escape => {
                        self.help.close();
                        return;
                    }
                    egui::Key::Backspace => {
                        self.help.query.pop();
                        self.help.scroll = 0.0;
                    }
                    egui::Key::ArrowDown => self.help.scroll += STEP,
                    egui::Key::ArrowUp => self.help.scroll -= STEP,
                    egui::Key::PageDown => self.help.scroll += STEP * 4.0,
                    egui::Key::PageUp => self.help.scroll -= STEP * 4.0,
                    egui::Key::Home => self.help.scroll = 0.0,
                    _ => {}
                },
                egui::Event::Text(text) => {
                    if text == "?" && self.help.query.is_empty() {
                        self.help.close();
                        return;
                    }
                    self.help.query.push_str(&text);
                    // A new query is a new list, and a list you are already
                    // scrolled halfway down is not the list you just asked for.
                    self.help.scroll = 0.0;
                }
                _ => {}
            }
        }
        self.help.scroll = (self.help.scroll - wheel).max(0.0);
    }

    /// What takes the keyboard whole this frame, when anything does: a field
    /// being typed in, or a card or sheet that reads its own keys. While one
    /// is up the keymap, and every navigation key with it, is not reached
    /// (`route_keys`). The first that applies, in this order.
    fn key_taker(&self) -> Option<KeyTaker> {
        // A number being typed into a grade slider takes the keyboard whole,
        // as every field here does: `1` types a 1 rather than picking red.
        if self.grade_panel.is_typing() {
            return Some(KeyTaker::GradeTyping);
        }
        // The password card is a field over everything: a letter typed into
        // it must not quit or trash. Only the arrows get through
        // (`route_password`).
        if self.password.is_some() {
            return Some(KeyTaker::Password);
        }
        // While the rename field is up the keymap is bypassed entirely, so
        // typing a file name cannot trash the file it names.
        if self.rename.is_some() {
            return Some(KeyTaker::Rename);
        }
        // …and while the page number is open for typing, for the same reason
        // the duration number takes the keyboard whole: it is a field of
        // *digits*, and `1`/`2` are zoom levels.
        if self.page_field.is_some() {
            return Some(KeyTaker::PageField);
        }
        // A form field takes it whole for the same reason and one more: a
        // document's questions are answered in *words*, so `q` has to type a q
        // rather than quit the viewer over an unfinished form (§6 M8).
        if self.field_entry.is_some() {
            return Some(KeyTaker::FormField);
        }
        // Save-as has a name field in it, so it takes the keyboard whole for
        // the same reason — and reading its own keys is also what lets one set
        // of arrows mean four different things depending on where the focus
        // is, without four commands fighting over them in the keymap.
        if self.saveas.is_some() {
            return Some(KeyTaker::SaveAs);
        }
        // The Print card, for the same reason: it has a field in it, and its
        // arrows mean one thing per row.
        if self.print_dialog.is_some() {
            return Some(KeyTaker::Print);
        }
        // The signature card, which has a field of *words* in it on one tab and
        // a canvas on the other — and is modal either way, so it reads its own
        // three keys and lets nothing through (§6 M9).
        if self.sigpad.is_some() {
            return Some(KeyTaker::SignaturePad);
        }
        // The crop band's ratio field, the same way: `1` types a 1 there
        // rather than opening the field over again.
        if self.cropping()
            && self
                .edit
                .as_ref()
                .and_then(|s| s.crop.as_ref())
                .is_some_and(|c| c.field.is_some())
        {
            return Some(KeyTaker::CropField);
        }
        // Same for the strip's own fields — the text annotation, and the
        // duration number once it has been clicked open (`claims_keyboard`):
        // `q` types a q, and `1` types a 1 rather than picking red.
        if self.edit_mode
            && self
                .edit
                .as_ref()
                .is_some_and(crate::edit::EditState::claims_keyboard)
        {
            return Some(KeyTaker::EditField);
        }
        // …and for the help sheet, which is a filter field the moment it is up.
        // It swallows the keyboard whole: a sheet you can type into and a
        // keymap that also reads what you type is a sheet where searching for
        // "delete" deletes the file.
        if self.help.open {
            return Some(KeyTaker::Help);
        }
        // The find field, while it has the keyboard: a query is words, and
        // Space or an arrow in it must not turn the page.
        if self.find.as_ref().is_some_and(|f| f.focused) {
            return Some(KeyTaker::Find);
        }
        None
    }

    /// Would a navigation key be taken now? Not while something takes the
    /// keyboard whole (`key_taker`), nor while a pointer button is down: a
    /// departure held for a save that lands then is dropped, not taken.
    fn takes_departure(&self) -> bool {
        self.key_taker().is_none()
            && !self
                .egui_ctx()
                .is_some_and(|ctx| ctx.input(|i| i.pointer.any_down()))
    }

    fn route_keys(&mut self, ctx: &egui::Context) -> Vec<(Command, bool, Mods)> {
        let mut out = Vec::new();
        // `Esc` while the grade panel is being moved puts it back, and is
        // spent there: the keymap's `Esc` (leave the tool, leave the mode)
        // would be a second thing the one key did.
        if self.grade_panel.dragging()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            self.grade_panel.cancel_drag();
        }
        // A field or a card that takes the keyboard whole reads its own keys,
        // and the keymap is not reached (`key_taker`).
        if let Some(taker) = self.key_taker() {
            match taker {
                KeyTaker::GradeTyping => self.route_grade_typing(ctx),
                KeyTaker::SaveAs => self.route_save_as(ctx),
                KeyTaker::Print => self.route_print_dialog(ctx),
                KeyTaker::SignaturePad => self.route_signature_pad(ctx),
                KeyTaker::CropField => self.route_crop_field(ctx),
                KeyTaker::Help => self.route_help(ctx),
                KeyTaker::Password => out = self.route_password(ctx),
                KeyTaker::Rename
                | KeyTaker::PageField
                | KeyTaker::FormField
                | KeyTaker::EditField
                | KeyTaker::Find => {}
            }
            return out;
        }
        // The confirm questions do not take the keyboard at all any more: every
        // answer is an ordinary command that routes through the keymap —
        // `s s` saves and goes on (via `finish_save`), a navigation key
        // discards and goes (`guard_navigation`), `D` confirms the delete,
        // `Esc` stays.
        // What used to be a hand-rolled key sniffer here bypassed the keymap,
        // so a rebound `s` answered with the wrong key and the toast lied.
        //
        // Both questions expire in lockstep with their own toasts — a question
        // nobody can see must not still be arming keys. Expiry is the
        // do-nothing answer: stay here, keep the edits, keep the file.
        if let Some((_, asked_at)) = self.nav_confirm {
            if asked_at.elapsed() > ui::toast::CONFIRM_LIFETIME {
                self.nav_confirm = None;
            }
        }
        if self
            .delete_confirm
            .is_some_and(|asked| asked.elapsed() > ui::toast::CONFIRM_LIFETIME)
        {
            self.delete_confirm = None;
        }
        // The repeat flag rides along: it is what paces a *held* `j`/`l` up the
        // shuttle ladder instead of letting key repeat rocket it to 128×.
        let presses: Vec<(Chord, bool)> =
            ctx.input(|i| i.events.iter().filter_map(pressed_chord).collect());
        let contexts = self.contexts();
        for (chord, held) in presses {
            match self.keymap.lookup(&contexts, &self.pending_chords, chord) {
                Lookup::Match(cmd) => {
                    self.clear_chords();
                    // A compare is held by the key that started it, whichever
                    // key that is bound to, until it comes up (`tick_compare`).
                    // Key repeat is the same press still going.
                    if cmd == Command::GradeCompare && !held {
                        let time = ctx.input(|i| i.time);
                        self.grade_panel.press_compare(chord.key, time);
                    }
                    out.push((cmd, held, chord.mods));
                }
                Lookup::Prefix => {
                    // The clock starts on the *first* chord of a sequence, so
                    // the helper modal's delay is measured from when the hand
                    // stopped rather than restarted by every letter typed.
                    self.pending_chords_at.get_or_insert(Instant::now());
                    self.pending_chords.push(chord);
                }
                Lookup::None => {
                    // An unbound key ends any sequence in progress — `s x` must
                    // not leave `s` armed for the next keystroke. Esc is not a
                    // special case here: it is bound, so it *matches*, and the
                    // arm above clears the sequence before it runs.
                    self.clear_chords();
                }
            }
        }
        out
    }

    // ── Frame ──────────────────────────────────────────────────────────────

    /// When the frame asked for runs even if the compositor never calls for
    /// it (`graphics::HIDDEN_FRAME`).
    fn overdue_at(&self) -> Option<Instant> {
        let asked = self.gfx.as_ref()?.redraw_asked()?;
        Some(asked + crate::graphics::HIDDEN_FRAME)
    }

    /// When the event loop next has to wake up by itself: a scheduled repaint,
    /// an overdue frame, or the next look at the disk. The last one wakes the
    /// loop without drawing anything.
    fn next_wake(&self) -> Option<Instant> {
        [self.repaint_at, self.overdue_at(), self.watch_deadline()]
            .into_iter()
            .flatten()
            .min()
    }

    /// Run a frame; draw it when the window is `shown`.
    fn redraw(&mut self, event_loop: &ActiveEventLoop, shown: bool) {
        self.repaint_at = None;
        if let Some(gfx) = &self.gfx {
            gfx.frame_started();
        }
        // Drain first, so the very first frame already carries whatever the
        // workers finished while wgpu was starting up (§4.1).
        self.poll_workers();
        let (raw_input, ctx) = {
            let Some(gfx) = &mut self.gfx else { return };
            (
                gfx.egui_state.take_egui_input(&gfx.window),
                gfx.egui_ctx.clone(),
            )
        };

        let mut full_output = ctx.run_ui(raw_input, |ui| self.frame(ui));

        let platform_output = std::mem::take(&mut full_output.platform_output);
        let Some(gfx) = &mut self.gfx else { return };
        gfx.egui_state
            .handle_platform_output(&gfx.window, platform_output);

        if self.quit {
            event_loop.exit();
            return;
        }

        let repaint_delay = full_output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|vp| vp.repaint_delay);
        // The device scale taken from `FullOutput` rather than read out of the
        // context mid-frame: this is the value egui-wgpu actually tessellates
        // and presents with, so a physical pixel count (`viewport_px`, and
        // through it every vector raster size) cannot disagree with the frame
        // it was computed for.
        self.pixels_per_point = full_output.pixels_per_point;
        let now = Instant::now();
        let animating = self.is_animating(now);
        // **A loop has to be woken to notice it ran out of file.** The wrap is
        // normally asked for while the clip is still playing, and a playing
        // clip is already asking for frames — but if the end gets past that
        // lead the controller has *stopped*, and a stopped clip asks for
        // nothing at all. So while the loop is on and nothing is playing, the
        // event loop takes a slow pulse: enough to catch the end, far short of
        // a repaint policy. Answered here because the borrow below is of one
        // field and this question is of the whole app.
        let loop_pulse = self.looping
            && self.has_transport()
            && !self.player.as_ref().is_some_and(Player::is_playing);
        let chord_deadline = self
            .pending_chords_at
            .map(|at| at + ui::chords::DELAY)
            .filter(|at| *at > now);
        let shot = self.debug.as_mut().and_then(|d| d.take_shot_path(now));
        let debug_deadline = self.debug.as_ref().and_then(DebugScript::next_deadline);
        let Some(gfx) = &mut self.gfx else { return };

        // A hidden window does its work without drawing: nobody sees the
        // picture, and the compositor may hold on to every frame it has.
        let drawn = shown || shot.is_some();
        if !gfx.present(full_output, drawn, shot.as_deref()) {
            gfx.request_redraw();
            return;
        }
        if drawn && !self.logged_first_frame {
            self.logged_first_frame = true;
            log::info!(
                "t+{:>6.1}ms  window-mapped  {}x{} @{}x",
                crate::since_start_ms(),
                gfx.surface_config.width,
                gfx.surface_config.height,
                self.pixels_per_point
            );
            if let Some(d) = &mut self.debug {
                d.started = Some(Instant::now());
            }
        }

        // Repaint policy: egui says when it next needs a frame; anything the
        // app is animating needs the next one immediately.
        if animating {
            gfx.request_redraw();
        } else {
            let mut next: Option<Instant> = None;
            if let Some(delay) = repaint_delay {
                if delay.is_zero() {
                    gfx.request_redraw();
                    return;
                }
                if delay < Duration::from_secs(3600) {
                    next = Some(now + delay);
                }
            }
            if let Some(deadline) = debug_deadline {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // A frame the controller was asked for but has not published yet:
            // it lands in a few milliseconds and there is no event to carry it.
            if self
                .player
                .as_ref()
                .is_some_and(crate::playback::Player::awaiting_frame)
            {
                let deadline = now + Duration::from_millis(4);
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            if loop_pulse {
                let deadline = now + Duration::from_millis(120);
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // The `s` card's delay is the one deadline nothing else can carry:
            // the key that armed it was the last event, and if no frame is
            // asked for the card never appears.
            if let Some(deadline) = chord_deadline {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // A looping animation wakes up for its next frame and not before:
            // a 10 fps gif has no business asking for 60 repaints a second.
            if let Some(deadline) = self.anim.as_ref().map(|a| a.next_deadline(now)) {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // §4.4's 220 ms re-render debounce: one more link in the same
            // chain, exactly as M2's handoff note anticipated.
            if let Some(deadline) = self.vector.as_ref().and_then(VectorView::deadline) {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // The search waits for typing to pause, and the pause is the
            // last event there is.
            if let Some(deadline) = self.find_deadline() {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // A toast that is up but standing still: one wake-up, at the
            // moment it begins to leave, rather than 480 frames of plate.
            if let Some(deadline) = self.toasts.fade_starts_at(now) {
                next = Some(next.map_or(deadline, |n| n.min(deadline)));
            }
            // The same bargain for the position indicator's hold — plus the
            // 250 ms after a navigation at which `upload_neighbors` decides
            // the move has settled and starts prefetching, which was riding on
            // the linger's frames and would otherwise wait for the next event.
            if let Some(at) = self.navigated_at {
                for deadline in [
                    at + Duration::from_millis(250),
                    at + POSITION_LINGER.saturating_sub(POSITION_FADE),
                ] {
                    if deadline > now {
                        next = Some(next.map_or(deadline, |n| n.min(deadline)));
                    }
                }
            }
            // …and the same bargain again for the zoom readout's hold.
            if let Some(at) = self.zoom_shown_at {
                let deadline = at + ZOOM_LINGER.saturating_sub(POSITION_FADE);
                if deadline > now {
                    next = Some(next.map_or(deadline, |n| n.min(deadline)));
                }
            }
            self.repaint_at = next;
        }
    }

    fn is_animating(&self, now: Instant) -> bool {
        let fading = self.image.is_some()
            && self
                .swapped_at
                .map(|at| now.duration_since(at) < CROSSFADE)
                .unwrap_or(false);
        let playing = self.player.as_ref().is_some_and(Player::is_playing);
        let strip_awake = self
            .player
            .as_ref()
            .filter(|p| p.kind().is_some())
            .is_some_and(|p| now < p.strip_deadline());
        // A print being played, and its strip still fading — the same two
        // reasons a clip keeps the loop awake (the review's third item).
        let printing = self
            .print_transport()
            .is_some_and(|p| p.is_playing() || now < p.strip_deadline());
        let springing = self
            .scrub_spring
            .is_some_and(|(_, at)| now.saturating_duration_since(at) < SCRUB_SPRING);
        // A sleeve arriving. Bounded by its own length, so it stops asking for
        // frames the moment it is fully up — the picture does not move again
        // after that, and an audio file is otherwise one of the quietest
        // things this viewer draws.
        let cover_fading = self
            .cover
            .as_ref()
            .is_some_and(|c| now.saturating_duration_since(c.shown_at) < COVER_FADE);
        fading
            || cover_fading
            || playing
            || strip_awake
            || printing
            || springing
            // A scripted drag is played one phase per frame and there is no
            // input event to carry it (§8).
            || self.synth.is_some()
            || self.hand.is_some()
            // A hold that has not moved produces no input events, and the
            // moment it becomes a bypass has to arrive anyway.
            || self.press_started.is_some()
            || self.gestures.is_animating(now)
            // A hover fading out after the pointer has left produces no input
            // events of its own; without this the trail freezes half-lit.
            || self.hovers.animating()
            || self.field_hovers.animating()
            || self.link_hovers.animating()
            // The find and password cards' buttons, the same.
            || self.find.as_ref().is_some_and(|f| f.hovers.animating())
            || self.password.as_ref().is_some_and(|c| c.hovers.animating())
            // The blank state's buttons keep their own, for the same reason.
            || self.blank_hovers.animating()
            // …and the menu's rows have fades of their own, on their own
            // tracker.
            || self.menu.as_ref().is_some_and(ui::menu::Menu::animating)
            // A toast is a still picture for all but the last 250 ms of its
            // life; only the fade is an animation (`Toasts::fade_starts_at`
            // wakes the loop for it).
            || self.toasts.is_animating(now)
            // The click-landed flash, which is the one animation that exists
            // precisely because nothing else on screen is moving yet.
            || self
                .play_flash
                .is_some_and(|(at, _)| now.saturating_duration_since(at) < PLAY_FLASH)
            // The position indicator, but only over its fade: the hold before
            // it is a number sitting still, which the repaint policy wakes up
            // for once rather than sixty times a second.
            || self.navigated_at.is_some_and(|at| {
                let age = now.duration_since(at);
                age < POSITION_LINGER && POSITION_LINGER.saturating_sub(age) <= POSITION_FADE
            })
            // The zoom readout's fade, on the same terms. Its *hold* needs no
            // frames either — while the zoom is still moving the gesture or the
            // animation is already keeping the loop awake.
            || self.zoom_shown_at.is_some_and(|at| {
                let age = now.saturating_duration_since(at);
                age < ZOOM_LINGER && ZOOM_LINGER.saturating_sub(age) <= POSITION_FADE
            })
    }

    /// One egui frame: uploads, input, commands, then everything that draws.
    ///
    /// Uploads happen *inside* the frame because egui only knows the real
    /// maximum texture side once the frame's raw input is installed, and it
    /// asserts against it (M0 progress log).
    fn frame(&mut self, ui: &mut egui::Ui) {
        self.upload_pending(ui.ctx());
        let window = ui.max_rect();
        let painter = ui.painter().clone();
        painter.rect_filled(window, 0, BG);
        self.window = window;
        // **The stage.** A docked grade panel takes its width from the side
        // of the window, and the picture, the gestures, the edit toolbar,
        // the toasts and every other overlay are laid out in what is left —
        // beside the panel, never under it. Everything below is handed this
        // `area`, so it is the one place that has to know.
        let area = if self.grade_shown() {
            self.grade_panel.stage(window)
        } else {
            self.grade_panel.rest();
            window
        };
        // The crop tool's angle ruler takes a band off the bottom of the stage
        // the same way, so the frame being straightened is fitted above it
        // rather than under it — and the toasts land above it with the rest.
        let area = match self.ruler_shown() {
            true => straighten::stage(area),
            false => area,
        };

        let mut input = self.gather_input(ui.ctx(), area);
        self.apply_hand_drag(&mut input, area);
        // Edit mode takes the swipe away — see `Gestures::set_swipe_navigates`.
        // Re-stated every frame rather than at the `Tab`, so there is no path
        // into or out of the mode that can forget to say it.
        self.gestures.set_swipe_navigates(!self.edit_mode);
        self.sync_edit_clock();
        self.sync_edit_page();
        self.upload_neighbors(ui.ctx(), &input);
        // Both are answered by whatever claims the pointer below; anything they
        // are still holding from last frame is stale.
        self.cursor = None;
        self.bar_hot = None;
        self.ruler_hot = None;
        self.loupe.hover = None;

        // Gestures first: a drag that lands this frame should be reflected in
        // what this frame draws, not in the next one.
        let mut commands: Vec<(Command, bool, Mods)> = Vec::new();

        // Whatever the bus asked for while the loop was asleep. They go through
        // the router exactly as the keys do, which is the whole point of
        // turning them into commands (`mpris_command`).
        for action in std::mem::take(&mut self.mpris_actions) {
            if let Some(cmd) = self.mpris_command(action) {
                commands.push((cmd, false, Mods::NONE));
            }
        }

        // ── The help sheet is modal, for the pointer as well as the keyboard ─
        //
        // It already took every keystroke (`route_help`), and it draws a scrim
        // over the whole window — but the pointer went straight through both.
        // A click meant for a sheet you are reading would seek the video, pick
        // a tool, or start a swipe on a picture you cannot see, which is the
        // app acting on a window nobody is looking at. So while it is up
        // nothing below it sees the pointer at all, and a press on the scrim
        // means what a press outside any modal means: dismiss.
        if self.help.open {
            if input.pointer_pressed {
                let on_sheet = input
                    .pointer
                    .map(|p| area.center() + egui::vec2(p.x, p.y))
                    .is_some_and(|pos| self.help.on_sheet(pos));
                if !on_sheet {
                    self.help.close();
                }
                // Spent either way: a press on the sheet is not a press on the
                // picture, and a press that dismissed it is not one either.
                self.swallow_press = true;
            }
            self.scrub = None;
            self.bar_press = None;
            self.press_started = None;
        }
        if !input.pointer_down && !input.pointer_pressed {
            self.swallow_press = false;
        }

        // ── The `s` chord card ──────────────────────────────────────────────
        //
        // A click answers a pending chord the way an unbound key does:
        // cancel. The card is not a modal — no scrim, the picture under it is
        // still the picture — but the press that put it away is spent on the
        // putting-away, not on whatever the card happened to be covering. A
        // press *before* the card is up (inside the 175 ms) cancels too, and
        // that one goes through: nothing was on screen to aim a dismissal at,
        // so the click means what it always meant.
        if input.pointer_pressed && !self.pending_chords.is_empty() {
            if self.chord_rows(input.now).is_some() {
                self.swallow_press = true;
            }
            self.clear_chords();
        }

        // ── The right-click menu ────────────────────────────────────────────
        //
        // Opened by the right button anywhere but under the help sheet, and —
        // like the sheet — modal for the pointer while it is up.
        // Not over a modal that is waiting for an answer: a menu on top of the
        // rename field or the export dialog would be two things asking at once.
        let modal_up = self.help.open
            || self.rename.is_some()
            || self.saveas.is_some()
            || self.print_dialog.is_some()
            || self.sigpad.is_some()
            || self.nav_confirm.is_some()
            || self.password.is_some();
        // **On a model the right button is the camera's**, so the menu cannot
        // open on the press — it would flash open under every pan. It opens on
        // a release that did not travel, which is the same "a click is a press
        // that stayed put" rule the gesture machine's `Tap` runs on. Everywhere
        // else the press still opens it: a menu that waits for the release is a
        // menu that feels slow, and only the model has a reason to pay for it.
        let deferred_menu = self.is_model_view()
            && self.model.as_ref().is_some_and(|v| !v.is_frozen())
            && !self.edit_mode;
        let menu_now = if deferred_menu {
            if input.secondary_pressed {
                self.secondary_travel = Some(0.0);
            } else if input.secondary_down {
                if let Some(t) = &mut self.secondary_travel {
                    *t += input.pointer_delta.x.abs() + input.pointer_delta.y.abs();
                }
            }
            input.secondary_released && self.secondary_travel.take().is_some_and(|t| t < CLICK_SLOP)
        } else {
            self.secondary_travel = None;
            input.secondary_pressed
        };
        if !modal_up && menu_now {
            if let Some(pos) = input.pointer.map(|p| area.center() + egui::vec2(p.x, p.y)) {
                // A right-click puts down whatever a left one would have: a
                // half-drawn marquee, an open dropdown, a live scrub. None of
                // them is a thing you meant to leave running under a menu.
                self.scrub = None;
                self.bar_press = None;
                if let Some(state) = &mut self.edit {
                    state.close_menus();
                    state.marquee = None;
                }
                self.menu = Some(self.context_menu(pos));
            }
        } else if self.menu.is_some() {
            if let Some(cmd) = self.menu_pointer(area, &input) {
                commands.push((cmd, false, Mods::NONE));
            }
        }
        // Who the pointer belongs to, decided once (see `PointerOwner`). The
        // `modal` name is kept for the hard block — the sheet, the menu, the
        // swallowed press — and `owner.reaches_view()` is the gate every layer
        // under a card now sits behind.
        let owner = PointerOwner::of(
            self.help.open || self.swallow_press || self.menu.is_some(),
            // `modal_up` carries the help sheet too, which is harmless: a block
            // wins over a card, and the sheet is both.
            modal_up,
        );
        let modal = owner.blocks_all();
        let to_view = owner.reaches_view();
        // **The grade panel takes the pointer before anything else can
        // read it**: a drag on a slider is not a swipe, a pan, a page turn
        // or an annotation, the wheel over the panel scrolls the panel and
        // zooms nothing, and a press that began on it stays its own until
        // the button is up (`gradepanel::Panel::pointer`). Every layer below
        // is gated on `to_view`, so this is where it stops them.
        let paneled = if to_view {
            self.grade_panel_pointer(ui.ctx(), &input, area)
        } else {
            // Not the panel's this frame: a drag it held ends here unapplied,
            // and a button still down is not its press when it comes back.
            self.grade_panel.yield_pointer(input.pointer_down);
            false
        };
        let to_view = to_view && !paneled;

        // One step of a scripted drag (§8), taken once and shared by the two
        // view-mode layers below — see `scripted_pointer` for why it is stepped
        // here rather than by each of them.
        let scripted = (to_view && !self.edit_mode)
            .then(|| self.scripted_pointer())
            .flatten();
        // The page number claims its own press before anything else can read
        // it as a swipe (§6 M7) — a drag on it turns pages and nothing else.
        // The find card first: a press on it is never a pan or a selection.
        // A selection drag owns the pointer until it is released: crossing
        // the find card, a field or a link it passes over nothing.
        let selecting = to_view && self.page_text.select.pressing();
        let finding = to_view && !selecting && self.find_pointer(area, &input);
        let paging = to_view && !selecting && !finding && self.page_pointer(area, &input, scripted);
        // Then the document's own form fields (§6 M8). A press on one is *not*
        // claimed — see `form_pointer`: a drag is a pan wherever it starts, and
        // what makes a click a fill is that it did not travel.
        let filling = to_view
            && !selecting
            && !paging
            && !finding
            && self.form_pointer(area, &input, scripted);
        // Then the document's own links, on the same terms and **after** the
        // fields: where a link and a field overlap the field is the one that
        // can be answered, and a click that filled a box and followed a link
        // at once would be one click doing two things.
        //
        // Whoever got there first is passed *in* rather than short-circuited
        // out, so the link layer is still entered and still puts its own hover
        // down — a hint left glowing under an open combo list is a hint for a
        // link nothing can reach.
        let linking = to_view
            && self.link_pointer(
                area,
                &input,
                scripted,
                selecting || finding || paging || filling,
            );
        // Then the text: a press on a character selects, a press anywhere
        // else is left to the pan and the swipe. After the links, so a click
        // on a link still follows it.
        let texting = to_view
            && self.text_pointer(
                area,
                &input,
                scripted,
                finding || paging || filling || linking,
            );
        // **The print's strip claims the pointer before the orbit does** (the
        // review's third item). A press on the scrubber is a scrub, and a press
        // anywhere else on a model is an orbit — which is the same ordering the
        // page number and the form fields already have against the pan, and the
        // reason it has to come first: `model_pointer` claims *every* drag.
        let printing = to_view && self.print_pointer(area, &input);
        // The orbit camera takes the drag on a model, before the gesture
        // machine can read it as a swipe or a dismiss (§6 M11) — and therefore
        // before a card could have stopped it by claiming the drag, which is
        // why `to_view` and not `!modal` is the gate here.
        let orbiting = to_view
            && !printing
            && self.is_model_view()
            && self.model_pointer(area, &input, scripted);
        // A press on a scrubber claims the pointer for the whole drag: a seek
        // is never also a swipe.
        let scrubbing =
            to_view && !paging && !filling && !linking && self.media_pointer(area, &input);
        // The edit layer gets first refusal on the pointer: a drag with a tool
        // in hand is an annotation, not a pan (`edit/mod.rs`). The `Pan` tool
        // is what hands it back.
        // The password card's buttons, over everything else on the page.
        let unlocking = !modal && self.password.is_some() && {
            self.password_pointer(area, &input);
            true
        };
        let claimed = paneled
            || finding
            || paging
            || filling
            || linking
            || texting
            || unlocking
            || (!modal && self.edit_pointer(area, &input));
        // A frame in which the loupe was not told where the mouse is — the
        // panel had the pointer, a slider is held, a card is up — is a frame
        // it is not shown in, and the next showing fades in from nothing.
        if self.loupe.hover.is_none() {
            self.loupe.hide();
        }
        // The toolbar press is over once the button is up — including the case
        // where the click that ended it also left edit mode, and `edit_pointer`
        // will not run again to notice.
        //
        // A scripted drag is exempt: it replaces the pointer wholesale inside
        // `edit_pointer` (§8) while the *real* button is never down, so this
        // would tear down every synthetic press one frame after it was made
        // and no scripted click could ever complete. That is why press → move
        // → release on a button was unreachable from a script until now.
        if !input.pointer_down && self.synth.is_none() {
            self.bar_press = None;
        }
        // A hold on the picture peels the edits off, in either mode. Decided
        // before the gesture machine runs so a bypassing hold is not also a
        // pan, and after `edit_pointer` so a tool's drag is never one. A hold
        // on a modal is not a hold on the picture.
        self.tick_bypass(&input, claimed || !to_view, scrubbing);
        // **A model reaches the machine, but only for the swipe.** The camera
        // owns zoom on a model, so the wheel and the pinch are taken off the
        // input before the machine sees them — `model_pointer` has already
        // spent them on the dolly, and a notch that also zoomed the quad the
        // render was drawn into would leave the view above fit, which turns the
        // pan-x handoff into a pan and costs the swipe. With the scale pinned
        // at fit, every horizontal drag hands off and every vertical one
        // dismisses: exactly what a folder of mixed media needs (§6 M11,
        // revised 2026-08-09).
        if self.is_model_view() {
            input.wheel.clear();
            input.zoom_delta = 1.0;
        }
        if !claimed && !scrubbing && !orbiting && to_view && !self.is_audio_view() {
            for event in self.gestures.update(&input) {
                match event {
                    GestureEvent::Navigate(offset) => self.navigate(offset, input.now, true),
                    GestureEvent::Dismiss => self.request_quit(),
                    // The one page turn that slides: the hand was already
                    // carrying the page across the window, and the transition
                    // is the rest of that motion.
                    GestureEvent::PageStep(delta) => self.page_step(delta, &input, true),
                    // A click on a video is its play/pause control (§delightstack
                    // Video: the whole surface toggles). A drag never gets here —
                    // Tap fires only for a press that stayed a click, and a
                    // *hold* is the bypass, not a click.
                    //
                    // Edit mode gets it too, as long as the hand is the tool:
                    // a clip you are trimming is a clip you need to be able to
                    // start and stop, and the press that would have drawn
                    // something never reaches here (`claimed`).
                    GestureEvent::Tap => {
                        if self.has_transport() {
                            self.execute(Command::PlayPause, &input, false, Mods::NONE);
                            self.flash_play(input.now);
                        }
                    }
                }
            }
        } else {
            // Not the machine's pointer this frame, but a zoom already on
            // its way still arrives — the loupe's, let go over the panel.
            self.gestures.tick(input.now);
        }
        // The cursor, decided once. Whatever claimed the pointer has already
        // said what it wants (`self.cursor`); with nothing claiming it, a
        // zoomed image advertises that it can be dragged and says so harder
        // while it is being dragged.
        let pointer_pos = input.pointer.map(|p| area.center() + egui::vec2(p.x, p.y));
        // Kept for `draw_overlays`, which hit-tests the info bar's dates
        // against it and has no `Input` of its own.
        self.pointer_pos = pointer_pos;
        if modal {
            // Nothing under the sheet may advertise itself: a grab cursor over
            // a scrim promises a drag that cannot happen.
            self.cursor = Some(egui::CursorIcon::Default);
        }
        if self.cursor.is_none() {
            if let Some(pos) = pointer_pos {
                // The rest of the chrome: a button is a button wherever it is.
                let on_button = self.toasts.button_hit(pos).is_some()
                    || self
                        .blank_hits
                        .as_ref()
                        .is_some_and(|h| h.at(pos).is_some())
                    || self
                        .transport_hits
                        .as_ref()
                        .is_some_and(|h| h.glyph.contains(pos));
                let on_bar = self
                    .transport_hits
                    .as_ref()
                    .is_some_and(|h| h.bar.expand2(egui::vec2(4.0, 10.0)).contains(pos));
                if on_button {
                    self.cursor = Some(egui::CursorIcon::PointingHand);
                } else if on_bar {
                    self.cursor = Some(if self.scrub.is_some() {
                        egui::CursorIcon::Grabbing
                    } else {
                        egui::CursorIcon::Grab
                    });
                }
            }
        }
        let cursor = self.cursor.unwrap_or(match self.gestures.phase() {
            gesture::Phase::PanX | gesture::Phase::PinchZoom | gesture::Phase::PanYDismiss => {
                egui::CursorIcon::Grabbing
            }
            _ if self.gestures.is_zoomed() => egui::CursorIcon::Grab,
            _ => egui::CursorIcon::Default,
        });
        if std::env::var_os("DLV_DEBUG_FIELDS").is_some() {
            // The cursor is chrome a screenshot cannot photograph — the shot is
            // read back from the surface texture and the compositor draws the
            // pointer somewhere else entirely — so the only honest way to check
            // what a handle promises is to log what the frame asked for.
            log::info!("cursor: {cursor:?} pointer={pointer_pos:?}");
        }
        ui.ctx().set_cursor_icon(cursor);
        // The hover and press fades, advanced once a frame off what the pointer
        // is over and what it is holding down.
        // The page number is chrome too, and shares the one hover tracker so
        // it and a toolbar button can never be warm at the same time.
        let hot = self
            .bar_hot
            .or_else(|| self.page_hot.then_some(ui::editbar::Hit::Page));
        let pressed = self
            .bar_press
            .filter(|_| input.pointer_down)
            .map(|(hit, _, _)| hit)
            .filter(|hit| Some(*hit) == hot);
        self.hovers.tick(hot, pressed, pointer_pos, input.now);
        // The form's fields have a tracker of their own: they are keyed by
        // where they are on the page rather than by which control they are, so
        // they cannot share the chrome's.
        self.field_hovers.tick(
            self.field_hot,
            self.field_press.as_ref().map(|p| p.which),
            pointer_pos,
            input.now,
        );
        // The links keep a third, for the reason the second one exists.
        self.link_hovers.tick(
            self.link_hot,
            self.link_press.as_ref().map(|p| p.which),
            pointer_pos,
            input.now,
        );

        commands.extend(self.route_keys(ui.ctx()));
        self.tick_compare(ui.ctx());
        let scripted = self.debug.as_mut().and_then(|d| d.due(input.now));
        match &scripted {
            Some(Step::Cmd(cmd, arg)) => {
                // `confirm=some text` fills the open annotation field before
                // the confirm commits it — the text tool's answer to
                // `rename=`'s problem (§8).
                if *cmd == Command::Confirm {
                    if let Some(text) = arg {
                        // Whichever field is open — the annotation's, or a form
                        // field's in view mode (§6 M8). They are never both.
                        if let Some(pad) = &mut self.sigpad {
                            pad.name = text.clone();
                        } else if let Some(entry) = self.edit.as_mut().and_then(|s| s.text.as_mut())
                        {
                            entry.text = text.clone();
                        } else if let Some(entry) = &mut self.field_entry {
                            entry.text = text.clone();
                        } else if let Some(field) = &mut self.page_field {
                            field.text = text.clone();
                        }
                    }
                }
                commands.push((*cmd, false, Mods::NONE));
            }
            Some(Step::Drag(from, to)) => {
                self.synth = Some(SynthDrag {
                    from: *from,
                    to: *to,
                    phase: 0,
                });
            }
            Some(Step::HandDrag(from, to)) => {
                self.hand = Some(SynthDrag {
                    from: *from,
                    to: *to,
                    phase: 0,
                });
                self.hand_last = None;
            }
            // …and a model takes it too, now that the camera has given the
            // primary drag back to the gesture machine (see `model_pointer`).
            // The refusal that used to live here was only ever a statement
            // about which layer owned the drag.
            Some(Step::Dismiss(drop)) => self.gestures.hold_dismiss(*drop),
            Some(Step::Swipe(offset)) => self.gestures.hold_handoff(*offset),
            Some(Step::PageDrag(offset)) => self.gestures.hold_page_handoff(*offset),
            Some(Step::PageDrop(offset)) => {
                self.gestures.hold_page_handoff(*offset);
                // The release, and then the app's own answer to it — the same
                // two lines the gesture loop runs, because a page turn that a
                // script started has to travel exactly as far as one a hand
                // started.
                for event in self.gestures.drop_page_handoff(&input) {
                    if let gesture::GestureEvent::PageStep(delta) = event {
                        self.page_step(delta, &input, true);
                    }
                }
            }
            Some(Step::Section(t)) => {
                let device = self.gpu().map(|(device, _, _)| device.clone());
                match (&mut self.model, device) {
                    (Some(view), Some(device)) if view.has_section() => {
                        // The plane's own units, straight in — this is the
                        // `Ctrl`-drag's destination without the drag.
                        view.set_section_t(&device, *t);
                    }
                    _ => log::warn!("DLV_DEBUG_CMDS: section= wants a model with a plane up (w)"),
                }
            }
            Some(Step::CutDrag(dx, dy)) => {
                let device = self.gpu().map(|(device, _, _)| device.clone());
                let height = area.height().max(1.0);
                match (&mut self.model, device) {
                    (Some(view), Some(device)) if view.has_section() => {
                        view.drag_section(&device, *dx, *dy, height);
                        log::info!(
                            "t+{:>6.1}ms  cutdrag  {dx:+.0},{dy:+.0} pt  →  t = {:.3}",
                            crate::since_start_ms(),
                            view.section.t
                        );
                    }
                    _ => log::warn!("DLV_DEBUG_CMDS: cutdrag= wants a model with a plane up (w)"),
                }
            }
            Some(Step::Menu(at)) => self.menu = Some(self.context_menu(*at)),
            Some(Step::Chord) => {
                self.pending_chords = vec![Chord::plain(egui::Key::S)];
                self.pending_chords_at = Some(Instant::now() - ui::chords::DELAY);
            }
            // Exactly what `GestureEvent::Tap` does above, which is the point:
            // a script that reproduced the flash some other way would not be
            // testing the flash.
            Some(Step::Tap) if self.has_transport() => {
                self.execute(Command::PlayPause, &input, false, Mods::NONE);
                self.flash_play(input.now);
            }
            Some(Step::Tap) => {}
            Some(Step::Type(text)) => {
                if let Some(pad) = &mut self.sigpad {
                    // The signature card's name field is the third thing that
                    // can be open and half-typed, and it is worth
                    // photographing for the same reason: the preview under it
                    // changes as the letters land.
                    pad.name = text.clone();
                } else if let Some(entry) = self.edit.as_mut().and_then(|s| s.text.as_mut()) {
                    entry.text = text.clone();
                } else if let Some(entry) = &mut self.field_entry {
                    // A form field's editor is the other thing that can be open
                    // and being typed into (§6 M8), and it has the same reason
                    // to be photographable half-typed: the plate and the accent
                    // border are a look a script has to be able to catch.
                    entry.text = text.clone();
                } else if let Some(field) = &mut self.page_field {
                    // And the page number's field is the fourth: it wears the
                    // same plate and border, and a script has to be able to
                    // photograph a page number mid-typing as well as land it.
                    field.text = text.clone();
                } else {
                    log::warn!("DLV_DEBUG_CMDS: type= with no field open");
                }
            }
            None => {}
        }
        // A click on a toast button is the same thing its key is — and, like
        // every other target, it is unreachable behind the sheet. Undo and
        // Save go through the command router the way the keys do; Discard and
        // Delete act directly, because their meaning is bound to the armed
        // question rather than to a bindable command.
        if input.pointer_released && !modal {
            if let Some(pos) = ui.ctx().input(|i| i.pointer.interact_pos()) {
                // The blank state's buttons are the keys they advertise, so
                // they go through the router exactly as the keys do.
                if let Some(hit) = self.blank_hits.as_ref().and_then(|h| h.at(pos)) {
                    commands.push((
                        match hit {
                            ui::blank::BlankHit::Open => Command::OpenFile,
                            ui::blank::BlankHit::Help => Command::Help,
                            ui::blank::BlankHit::Quit => Command::Quit,
                        },
                        false,
                        Mods::NONE,
                    ));
                }
                match self.toasts.button_hit(pos) {
                    Some(ui::toast::ToastAction::Undo) => {
                        commands.push((Command::Undo, false, Mods::NONE));
                    }
                    Some(ui::toast::ToastAction::Save) => {
                        commands.push((Command::Save, false, Mods::NONE));
                    }
                    Some(ui::toast::ToastAction::Discard) => self.discard_and_navigate(),
                    Some(ui::toast::ToastAction::Cancel) => {
                        self.cancel_saves();
                    }
                    Some(ui::toast::ToastAction::Delete)
                        if self.delete_confirm.take().is_some() =>
                    {
                        self.delete(input.now)
                    }
                    Some(ui::toast::ToastAction::Delete) | None => {}
                }
            }
        }
        for (cmd, held, mods) in commands {
            self.execute(cmd, &input, held, mods);
            if self.quit {
                return;
            }
        }
        // A navigation this frame may have handed a preloaded file straight to
        // `pending_doc`; uploading it *now* — same frame — is what keeps a
        // committed swipe from flashing an empty slot for one frame.
        self.upload_pending(ui.ctx());
        // A scripted `rename=new.png` fills the field it just opened and
        // commits — the one command whose effect needs typing, and the reason
        // a script step may carry a value at all (§8).
        if let (Some(Step::Cmd(Command::Rename, Some(name))), true) =
            (&scripted, self.rename.is_some())
        {
            let name = name.clone();
            self.commit_rename(name);
        }
        // `save-as=avif` picks the format the dialog just opened on — crossing
        // to the image tab if that is where the format lives — and
        // `save-as=name.png` types a file name instead. A later `confirm` step
        // is what actually saves.
        if let Some(Step::Cmd(Command::SaveAs | Command::SaveFrameAs, Some(arg))) = &scripted {
            let arg = arg.clone();
            // A dot in it is a file name; anything else is a format's own name.
            let is_name = arg.contains('.');
            if let Some(dialog) = &mut self.saveas {
                if is_name {
                    dialog.name = arg;
                    dialog.name_edited = true;
                } else if !dialog.select(&arg) {
                    log::warn!("DLV_DEBUG_CMDS: unknown save-as format '{arg}'");
                }
            }
        }
        // `print=1-2` puts a page range in the card the step just opened —
        // the one thing on it a command cannot reach. A later `confirm` is
        // what prints, and only once the printers have answered.
        if let Some(Step::Cmd(Command::Print, Some(range))) = &scripted {
            let range = range.clone();
            if let Some(dialog) = &mut self.print_dialog {
                dialog.set_range(range);
            }
        }

        self.ensure_edit_session();
        // The text tool draws bold, which means a face egui does not ship
        // (`annotate::install_fonts`). Loading it is a font-database walk,
        // so it happens the first time edit mode is actually open rather than
        // on the cold-start path §4.1 measures.
        if self.edit_mode {
            annotate::install_fonts(ui.ctx());
        }
        self.tick_media(ui.ctx(), input.now);
        // After `tick_media`, which is where a wrap, an end-of-file or a landed
        // seek has just changed what there is to report.
        self.sync_mpris();
        self.tick_vector(&input);
        self.tick_text(area, &input);
        self.tick_model(&input);
        self.tick_level(ui.ctx());
        self.tick_grade();
        self.tick_histogram();
        self.tick_meta();
        self.tick_preview_bake(ui.ctx());
        self.store_write(Some((input.now, input.pointer_down, ui.ctx())));
        // **After every tick that makes a texture, and before anything draws
        // one** (§6 M15): a video frame and an animation frame are rebuilt in
        // `tick_media` several times a second, so a rotation stated any earlier
        // would be overwritten by the next frame's own texture. `gather_input`
        // above reads the *previous* frame's answer, which is the same one,
        // because nothing between there and here rebuilds a texture.
        self.sync_user_orientation();
        self.track_zoom(&input);
        if self.has_file() {
            self.blank_hits = None;
            self.blank_hovers.tick(None, None, None, input.now);
            self.draw_content(&painter, area, input.now, pointer_pos, input.pointer_down);
        } else {
            self.draw_blank(&painter, area, &input, pointer_pos);
        }
        self.draw_overlays(ui, area, input.now);
        // Every control that has a tip said so while it was drawn; the one
        // under the pointer gets its card now, over everything. Not through
        // a modal: what is under its scrim cannot be reached, so it has
        // nothing to explain.
        let modal_up = modal_up || self.menu.is_some();
        ui::tooltip::finish(ui.ctx(), window, &self.keymap, !modal_up);
    }

    /// The empty window: the panel, its fades, and its pointer.
    ///
    /// It answers the pointer itself rather than going through the gesture
    /// layer, because there is nothing to gesture at — no picture to swipe,
    /// zoom or dismiss. What there is, is three buttons.
    fn draw_blank(
        &mut self,
        painter: &egui::Painter,
        area: egui::Rect,
        input: &gesture::Input,
        pointer: Option<egui::Pos2>,
    ) {
        let hot = pointer
            .filter(|_| self.menu.is_none() && !self.help.open)
            .and_then(|p| self.blank_hits.as_ref().and_then(|h| h.at(p)));
        if input.pointer_pressed {
            self.blank_press = hot;
        }
        if !input.pointer_down {
            self.blank_press = None;
        }
        self.blank_hovers.tick(
            hot,
            self.blank_press.filter(|p| Some(*p) == hot),
            pointer,
            input.now,
        );
        self.blank_hits = Some(ui::blank::draw(painter, area, &self.blank_hovers));
    }

    // ── Temporal media ─────────────────────────────────────────────────────

    fn is_audio_view(&self) -> bool {
        self.player
            .as_ref()
            .is_some_and(|p| p.kind() == Some(DocKind::Audio))
    }

    /// Does the song on screen have a sleeve — i.e. does the audio view lay
    /// itself out as picture-over-band rather than as one big waveform?
    ///
    /// The **probe's** answer, not the texture's. Asking "is the art uploaded
    /// yet" would put the waveform across the whole rect for as long as the
    /// decode took and then drop it into its band underneath the pointer, and
    /// a seek target that moves while you are aiming at it is worse than a
    /// slot that stays empty for a moment.
    fn has_cover_art(&self) -> bool {
        self.is_audio_view()
            && matches!(
                self.library.get(&self.path()),
                Some(Doc::Temporal(info)) if info.has_cover_art
            )
    }

    /// Draw the sleeve inside the slot [`ui::waveform::rects`] left for it.
    ///
    /// Nothing at all until the texture exists, which is the point of giving
    /// the waveform its band up front: the slot is empty for a moment and then
    /// has a picture in it, and neither event moves anything else.
    fn draw_cover(&self, painter: &egui::Painter, slot: egui::Rect, now: Instant) {
        let Some(cover) = self.cover.as_ref() else {
            return;
        };
        let rect = ui::waveform::art_fit(slot, cover.size);
        if rect.width() < 1.0 || rect.height() < 1.0 {
            return;
        }
        // Out-quad, the same curve the play flash leaves on: most of the alpha
        // spent early, so it reads as having arrived rather than as having
        // been slowly turned up.
        let t = (now.saturating_duration_since(cover.shown_at).as_secs_f32()
            / COVER_FADE.as_secs_f32())
        .clamp(0.0, 1.0);
        let alpha = 1.0 - (1.0 - t) * (1.0 - t);
        let tint = egui::Color32::from_white_alpha((alpha * 255.0).round() as u8);
        painter.add(
            egui::epaint::RectShape::filled(rect, ui::waveform::ART_CORNER, tint).with_texture(
                cover.handle.id(),
                egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
            ),
        );
    }

    /// One MPRIS action as the command it stands for (`mpris.rs`).
    ///
    /// `Play` and `Pause` are the only two the keymap has no key for — the
    /// transport is one toggle — so each is dropped when the transport is
    /// already the way it is asking for. That matters: a compositor that binds
    /// both `XF86AudioPlay` and `XF86AudioPause` to the same physical key would
    /// otherwise toggle twice.
    fn mpris_command(&mut self, action: crate::mpris::Action) -> Option<Command> {
        use crate::mpris::Action;
        let playing = self.player.as_ref().is_some_and(|p| p.is_playing());
        match action {
            Action::PlayPause => Some(Command::PlayPause),
            Action::Play => (!playing).then_some(Command::PlayPause),
            Action::Pause => playing.then_some(Command::PlayPause),
            // There is no Stop in the transport and there should not be: a
            // viewer's "stopped" is paused at the top of the file, which is
            // exactly where opening one leaves it.
            Action::Stop => {
                let now = Instant::now();
                if let Some(player) = self.player.as_mut().filter(|p| p.kind().is_some()) {
                    if playing {
                        player.play_pause(now);
                    }
                    player.seek_to(0);
                }
                None
            }
            Action::Next => Some(Command::NextSibling),
            Action::Previous => Some(Command::PrevSibling),
            Action::Quit => Some(Command::Quit),
        }
    }

    /// Tell the MPRIS thread what the transport is doing.
    ///
    /// Unconditional and once a frame: the handle drops anything that has not
    /// changed, so the cost of a frame that changed nothing is one comparison,
    /// and the UI thread's part in the exchange is never more than a channel
    /// send. **A file with no transport publishes the default snapshot** — a
    /// stopped player that can do nothing — rather than the service releasing
    /// its bus name: a name that comes and goes with every arrow key makes
    /// Waybar and playerctl flap on `NameOwnerChanged`, and would take the
    /// media keys away from the clip you are about to arrow back to.
    fn sync_mpris(&mut self) {
        if self.mpris.is_none() {
            return;
        }
        let snapshot = match self.player.as_ref().filter(|p| p.kind().is_some()) {
            Some(player) => {
                let state = player.state();
                crate::mpris::Snapshot::of(
                    &self.path(),
                    state.playing,
                    state.position_us,
                    state.duration_us,
                    state.volume as f64,
                )
            }
            None => crate::mpris::Snapshot::default(),
        }
        // Whether `Next`/`Previous` can do anything is a question about the
        // folder, not about the file — see `Snapshot::with_neighbors`.
        .with_neighbors(
            self.siblings.peek(-1).is_some(),
            self.siblings.peek(1).is_some(),
        );
        if let Some(mpris) = &mut self.mpris {
            mpris.publish(snapshot);
        }
    }

    /// Does the transport strip belong on screen at all? Video and Audio only
    /// — an animated still gets no controls, by design (§1).
    fn has_transport(&self) -> bool {
        self.player.as_ref().is_some_and(|p| p.kind().is_some())
    }

    /// **The print's transport** (the review's third item), when the file on
    /// screen is a toolpath. A mesh answers `None` and so does everything else,
    /// which is what makes every call site below a one-line `if let`.
    fn print_transport(&self) -> Option<&crate::print::PrintTransport> {
        self.model.as_ref()?.print.as_ref()
    }

    fn print_transport_mut(&mut self) -> Option<&mut crate::print::PrintTransport> {
        self.model.as_mut()?.print.as_mut()
    }

    /// **The pointer on a print's strip** (the review's third item) — the play
    /// glyph is a button, the bar is a scrubber, and everything else on the
    /// window belongs to the orbit camera.
    ///
    /// It is `media_pointer` with the player swapped for the print transport
    /// and the waveform arm gone: a print has no waveform, no edit-mode strip
    /// of its own, and no click-anywhere-to-play (the click-anywhere on a model
    /// is a drag, and the drag is the orbit's).
    fn print_pointer(&mut self, area: egui::Rect, input: &gesture::Input) -> bool {
        if self.print_transport().is_none() {
            return false;
        }
        let now = input.now;
        let moved = input.pointer_delta.x.abs() + input.pointer_delta.y.abs() > 0.1;
        // Sampled before the activity note wakes the strip: a press on an
        // *invisible* strip is a press on the model, not a blind seek.
        let strip_alpha = self
            .print_transport()
            .map(|p| p.strip_alpha(now))
            .unwrap_or(0.0);
        if moved || input.pointer_down || input.pointer_pressed {
            if let Some(print) = self.print_transport_mut() {
                print.note_activity(now);
            }
        }
        let Some(p) = input.pointer else {
            return self.scrub.is_some();
        };
        let pos = area.center() + egui::vec2(p.x, p.y);
        let (glyph, bar) = match self.transport_hits {
            Some(h) => (h.glyph, h.bar),
            None => return false,
        };
        if input.pointer_pressed {
            self.scrub_spring = None;
            if strip_alpha > 0.01 && glyph.expand(2.0).contains(pos) {
                let toast = self.print_transport_mut().and_then(|p| p.play_pause(now));
                let playing = self.print_transport().is_some_and(|p| p.is_playing());
                self.play_flash = Some((now, playing));
                if let Some(text) = toast {
                    self.toasts.notify(text, false);
                }
                self.scrub = None;
                return true;
            }
            self.scrub = (strip_alpha > 0.01 && bar.expand2(egui::vec2(4.0, 10.0)).contains(pos))
                .then_some(Scrub::Transport);
        }
        if self.scrub != Some(Scrub::Transport) {
            return false;
        }
        if input.pointer_down || input.pointer_pressed {
            let f = ((pos.x - bar.left()) / bar.width().max(1.0)).clamp(0.0, 1.0);
            if let Some(print) = self.print_transport_mut() {
                print.seek_fraction(f, now);
            }
            // The Range's rubber band, exactly as a clip's has it — one shared
            // function, so the two strips cannot stretch differently.
            self.scrub_overshoot = ui::transport::overshoot_past(bar, pos.x);
        }
        if input.pointer_released {
            self.scrub = None;
            if self.scrub_overshoot != 0.0 {
                self.scrub_spring = Some((self.scrub_overshoot, now));
                self.scrub_overshoot = 0.0;
            }
        }
        true
    }

    fn media_pointer(&mut self, area: egui::Rect, input: &gesture::Input) -> bool {
        if !self.has_transport() {
            self.scrub = None;
            return false;
        }
        let edit_mode = self.edit_mode;
        // Read before the player is borrowed, and read from the same place the
        // drawing reads it, so the band a click is measured against is the band
        // that is on screen.
        let has_art = self.has_cover_art();
        let moved = input.pointer_delta.x.abs() + input.pointer_delta.y.abs() > 0.1;
        let Some(player) = self.player.as_mut() else {
            self.scrub = None;
            return false;
        };
        // Sampled before the activity note below wakes the strip: a press on
        // an *invisible* strip is a click on the video, not a blind seek.
        let strip_alpha = player.strip_alpha(input.now);
        if moved || input.pointer_down || input.pointer_pressed {
            player.note_activity(input.now);
        }
        // The pointer arrives centered on the viewport (gesture space); the
        // seek targets are in screen points.
        let Some(p) = input.pointer else {
            return self.scrub.is_some();
        };
        let pos = area.center() + egui::vec2(p.x, p.y);
        let audio = player.kind() == Some(DocKind::Audio);

        // In edit mode the strip is always up (`draw_content` holds it at full
        // alpha), so a press on it is never a blind seek.
        let strip_alpha = if edit_mode { 1.0 } else { strip_alpha };
        if input.pointer_pressed {
            self.scrub_spring = None;
            // The play glyph is a button, not a scrubber — and it is the one
            // that was missing in edit mode, where the click-anywhere-on-the-
            // video reading is suppressed by whichever tool is in hand.
            if strip_alpha > 0.01
                && self
                    .transport_hits
                    .is_some_and(|h| h.glyph.expand(2.0).contains(pos))
            {
                if input.pointer_pressed {
                    player.play_pause(input.now);
                    let playing = player.is_playing();
                    self.play_flash = Some((input.now, playing));
                }
                self.scrub = None;
                return true;
            }
            // Only the seek *bar* scrubs: the labels are clicks like any other.
            let bar = self.transport_hits.map(|h| h.bar);
            self.scrub = if strip_alpha > 0.01
                && bar.is_some_and(|b| b.expand2(egui::vec2(4.0, 10.0)).contains(pos))
            {
                Some(Scrub::Transport)
            } else if audio && ui::waveform::rect(area, has_art).contains(pos) {
                Some(Scrub::Waveform)
            } else {
                None
            };
        }
        let Some(target) = self.scrub else {
            return false;
        };
        if input.pointer_down || input.pointer_pressed {
            // Captured: only x matters, clamped into the scrubber's own track,
            // so the drag can wander vertically without losing the seek.
            let f = match target {
                Scrub::Transport => self
                    .transport_hits
                    .map(|h| ((pos.x - h.bar.left()) / h.bar.width().max(1.0)).clamp(0.0, 1.0)),
                Scrub::Waveform => {
                    let r = ui::waveform::rect(area, has_art).shrink(1.0);
                    let p = egui::pos2(pos.x.clamp(r.left(), r.right()), r.center().y);
                    ui::waveform::seek_fraction(area, has_art, p)
                }
            };
            if let Some(f) = f {
                player.seek_fraction(f, input.now);
            }
            // The Range's rubber band. Past either end of the track the handle
            // keeps following the pointer, but asymptotically — so the drag
            // says "this is the end" by going elastic rather than by going
            // dead. Only the seek bar has it — the waveform is not a handle.
            self.scrub_overshoot = match (target, self.transport_hits.map(|h| h.bar)) {
                (Scrub::Transport, Some(b)) => ui::transport::overshoot_past(b, pos.x),
                _ => 0.0,
            };
        }
        if input.pointer_released {
            self.scrub = None;
            // Let go and it snaps back — `back-out(1.30)`, the same curve the
            // sub-fit zoom spring uses, so every spring in the app is one
            // spring.
            if self.scrub_overshoot != 0.0 {
                self.scrub_spring = Some((self.scrub_overshoot, input.now));
                self.scrub_overshoot = 0.0;
            }
        }
        true
    }

    /// How far the seek handle is displaced right now: the live drag's rubber
    /// band, or the tail of the spring that is putting it back.
    fn scrub_overshoot_at(&self, now: Instant) -> f32 {
        if self.scrub == Some(Scrub::Transport) {
            return self.scrub_overshoot;
        }
        match self.scrub_spring {
            Some((from, at)) => {
                let t =
                    now.saturating_duration_since(at).as_secs_f32() / SCRUB_SPRING.as_secs_f32();
                if t >= 1.0 {
                    0.0
                } else {
                    from * (1.0 - gesture::Easing::BackOut.apply(t))
                }
            }
            None => 0.0,
        }
    }

    /// Advance whatever is moving — the looping animation's frame, and the
    /// controller's newest decoded frame — into `self.image`, which is what
    /// the view transform draws. A video frame and a JPEG are the same thing
    /// by the time they get there (`video.rs`).
    fn tick_media(&mut self, ctx: &egui::Context, now: Instant) {
        // In edit mode the frame that plays is the *graded* frame — for the
        // animation that means the CPU grade on its way into the texture
        // (M6), and for a clip the frame shader's own uniforms (M5). Two
        // pipelines, one `EditDoc.grade`.
        // Borrowed, not cloned: this runs every frame, and a pen stroke's
        // point list has no business being copied sixty times a second.
        let neutral = dlv_doc::edit::EditDoc::default();
        let doc: &dlv_doc::edit::EditDoc = match self.showing_edits() {
            true => self.edit.as_ref().map(|s| &s.doc).unwrap_or(&neutral),
            false => &neutral,
        };
        let grade: GradeParams = doc.grade;
        // The gain is heard the same way the grade is seen: the preview *is*
        // the edit, so nudging it in edit mode changes what comes out of the
        // speakers immediately and a bypassing hold takes it back off.
        let gain = doc.gain_factor();
        // In edit mode an animation's annotations are painted live over the
        // texture, so only the grade goes into it; in preview mode there is no
        // drag to keep up with and the whole document is baked in, which is
        // what makes the pixelation real rather than a picture of one.
        let bake_fully = !self.edit_mode;
        if let Some(anim) = &mut self.anim {
            if let Some(tex) = anim.tick(ctx, now, doc, bake_fully) {
                self.image = Some(tex);
            }
        }
        // In edit mode the frame that plays is the *graded* frame: the grade
        // rides in the frame shader's own uniforms (`video.rs`), so grading a
        // clip is WYSIWYG at full playback rate and by construction — the
        // export walks the file through the same call.
        // The container's turn, restated onto every frame the way a still's
        // EXIF tag is: the pixels stay as decoded and the quad turns.
        let orientation = match self.library.get(&self.path()) {
            Some(Doc::Temporal(info)) => info.orientation,
            _ => Orientation::Normal,
        };
        let looping = self.looping;
        // Out of `self` while the device is borrowed, and put back after.
        let Some(mut player) = self.player.take() else {
            return;
        };
        let frame = self.gpu().and_then(|(device, queue, renderer)| {
            player.set_gain(gain);
            // `L`. Asked before the frame is taken, so the wrap is requested
            // on the same frame the end is reached rather than one after it.
            if looping {
                player.wrap_if_ending(now);
            }
            player.frame(device, queue, renderer, &grade)
        });
        self.player = Some(player);
        if let Some(frame) = frame {
            self.image = Some(Texture {
                _handle: None,
                id: frame.id,
                size: (frame.width, frame.height),
                orientation,
                user: Orientation::Normal,
            });
            // The frame the install deferred to (§4.1): now there are real
            // pixels for the placeholder to crossfade into.
            if self.video_swap_pending {
                self.video_swap_pending = false;
                self.swapped_at = Some(now);
                log::info!("t+{:>6.1}ms  real-frame-swapped", crate::since_start_ms());
            }
        }
    }

    fn draw_content(
        &mut self,
        painter: &egui::Painter,
        area: egui::Rect,
        now: Instant,
        pointer: Option<egui::Pos2>,
        pointer_down: bool,
    ) {
        let mut view = self.gestures.view();
        let x = self.gestures.handoff_offset(now);
        // The dismiss drop pushes the item away in depth — the Carousel's
        // `translateZ(circInOut(|y|/300) · −200)` behind a 100 px perspective.
        // Screen-space, that perspective is one magnification applied to the
        // whole transform: scale, pan and the drop itself all shrink by `k`,
        // which is exactly what makes it read as receding rather than as a
        // separate shrink-while-falling.
        let drop = self.gestures.dismiss_offset(now);
        let k = gesture::dismiss_scale(drop);
        view.scale *= k;
        view.pan = Vec2::new(view.pan.x * k, view.pan.y * k);
        // The page turn and the dismiss drop share the vertical axis; a drag is
        // committed to one or the other, so they are never both live.
        let dismiss = drop * k + self.gestures.page_offset(now);

        // The outgoing file leaves in the opposite direction from one viewport
        // away, so the pair reads as one strip sliding past.
        let mut standing_in = false;
        if let (Some(out), Some(slide)) = (&self.outgoing, self.gestures.slide()) {
            let p = slide.progress(now);
            let out_x = x - slide.direction * area.width();
            draw_item(
                painter,
                area,
                out,
                View::FIT,
                out_x,
                0.0,
                1.0 - p * 0.15,
                None,
            );
            let _ = p;
        } else if self.outgoing.is_some() {
            // No slide (instant keyboard switch): the old frame stands in until
            // the new file has pixels, so a held arrow key flips picture to
            // picture with no blank in between.
            let arrived = self.image.is_some()
                || self.placeholder.is_some()
                || self.vector.is_some()
                || self.is_audio_view();
            if arrived {
                self.outgoing = None;
            } else if let Some(out) = &self.outgoing {
                draw_item(painter, area, out, View::FIT, 0.0, 0.0, 1.0, None);
                standing_in = true;
            }
        }

        // The neighbors, one viewport to either side, while the strip is
        // displaced by a live drag or its snap-back — the Carousel's adjacent
        // slides. During a committed slide the outgoing item plays this part.
        if x != 0.0 && self.gestures.slide().is_none() {
            let w = area.width();
            for (o, nx, revealed) in [(-1isize, x - w, x > 0.0), (1, x + w, x < 0.0)] {
                if !revealed {
                    continue;
                }
                let Some(path) = self.siblings.peek(o) else {
                    continue;
                };
                match self.neighbors.iter().find(|(p, _)| p == path) {
                    Some((_, tex)) => draw_item(painter, area, tex, View::FIT, nx, 0.0, 1.0, None),
                    // No pixels of its own yet (a video, a PDF, a still
                    // mid-decode): a quiet slab at the file's own aspect,
                    // riding the same offset, with the warmed stand-in inside
                    // it when the warm lane found one — never its name.
                    None => {
                        let ghost = self.ghosts.iter().find(|(p, _)| p == path).map(|(_, t)| t);
                        if let Some(size) = ghost_size(self.doc_size(path), ghost) {
                            draw_ghost(painter, area, size, nx, ghost);
                        }
                    }
                }
            }
        }

        // **The pages either side, on the vertical axis — the swipe's whole
        // point.** The horizontal drag has always shown two files moving as
        // one strip; a page turn showed one page moving and a void behind it,
        // which is why it read as a lesser gesture than the swipe it is
        // spelled with. The neighbors ride the same offset one viewport away,
        // in the *same* view transform as the page in hand, so the pair is one
        // sheet of paper being pulled past the window rather than two pictures
        // that happen to be animating.
        //
        // One rule covers both halves of the gesture: the page before is a
        // viewport above and the page after is a viewport below, whether the
        // offset comes from a live drag or from the slide that a committed one
        // hands over to (during which the page has already changed, so the
        // page you came from *is* the neighbor on the side you came from).
        let page_y = self.gestures.page_offset(now);
        if page_y != 0.0 && self.vector.is_some() {
            let h = area.height();
            for (tex, y) in [
                (self.page_above.as_ref(), page_y - h),
                (self.page_below.as_ref(), page_y + h),
            ] {
                if let Some(tex) = tex {
                    draw_item(painter, area, tex, view, x, y, 1.0, None);
                }
            }
        }

        let fade = match (self.swapped_at, self.placeholder.is_some()) {
            (Some(_), false) => 1.0,
            (Some(at), true) => {
                (now.duration_since(at).as_secs_f32() / CROSSFADE.as_secs_f32()).clamp(0.0, 1.0)
            }
            (None, _) => 0.0,
        };
        // **The placeholder's job ends with the crossfade.** It was being kept
        // until the file changed, which was invisible only for as long as the
        // real picture happened to cover it — and a **crop** is precisely the
        // thing that stops being true: the moment one is applied the picture
        // on top shrinks, and yazi's thumbnail of the *whole* file is left
        // showing around it. That is the "original image with the cropped one
        // on top". `swapped_at` is set when the real pixels arrive, so a fade
        // of 1 means they are up and fully opaque; there is nothing left for a
        // second copy underneath to do but be wrong.
        if fade >= 1.0 {
            self.placeholder = None;
        }

        // Asked before anything borrows the textures, since the answer costs a
        // pass over the pixels the first time and none after that.
        let transparent = self.bg != Background::Theme && self.content_is_transparent();

        // In edit mode the picture on screen is the *edited* one: the graded
        // copy when the grade is live (`tick_grade`), through the crop when
        // one is applied. Both are `None` at the identity, and then this is
        // M1's draw exactly (§4.5's "free when untouched").
        let crop = self.preview_crop_px();
        let turn = self.preview_geometry();
        let whole = self.showing_outline();
        let main = match self.baked_still() {
            // Preview mode's exact answer, when it is ready. Everything else
            // falls back to the live preview, which is also what edit mode
            // uses and what a bypassing hold undoes.
            Some(tex) if !self.edit_mode && !self.bypass => Some(tex),
            // The compare takes the look off and nothing else: the crop and
            // the turn below still apply, and a RAW's `image` is its neutral
            // develop.
            _ if self.showing_edits() && self.comparing() => self.image.as_ref(),
            _ if self.showing_edits() => self.graded.as_ref().or(self.image.as_ref()),
            _ => self.image.as_ref(),
        };

        // **What goes behind the transparency** (§6 M12), and only when there
        // is transparency to go behind: an opaque photograph would only ever
        // have it hidden, and drawing a checkerboard nobody can see is a
        // per-frame cost for nothing.
        if let (Some(tex), true) = (main, transparent) {
            let placed = placed_rect(area, tex.display_size(), view, x, dismiss, crop);
            draw_background(painter, area, placed, self.bg);
        }

        match (self.placeholder.as_ref(), main) {
            (Some(p), Some(i)) => {
                draw_item(painter, area, p, view, x, dismiss, 1.0, None);
                draw_item_turned(painter, area, i, view, x, dismiss, fade, crop, turn, whole);
            }
            (Some(p), None) => draw_item(painter, area, p, view, x, dismiss, 1.0, None),
            (None, Some(i)) => {
                draw_item_turned(painter, area, i, view, x, dismiss, 1.0, crop, turn, whole)
            }
            // An audio file's picture is its waveform (§4.6) — unless the file
            // brought a picture of its own, in which case the sleeve takes the
            // top of the rect and the waveform takes a band under it.
            //
            // Deliberately outside `draw_item`'s world, like the waveform
            // always has been: neither of them slides with `x`, falls with
            // `dismiss`, or zooms with `view`. That is a decision about the
            // *pair* — a sleeve that swiped away from a waveform that stayed
            // would tear the view in half — so the art follows the waveform
            // rather than the pictures.
            (None, None) if self.is_audio_view() => {
                let path = self.path();
                let has_art = self.has_cover_art();
                if let Some(slot) = ui::waveform::rects(area, has_art).0 {
                    self.draw_cover(painter, slot, now);
                }
                match self.library.waveform(&path) {
                    Some(w) => {
                        let progress = self
                            .player
                            .as_mut()
                            .map(|p| ui::transport::progress(&p.state_at(now)))
                            .unwrap_or(0.0);
                        ui::waveform::draw(painter, area, has_art, w, progress);
                    }
                    None => ui::waveform::draw_pending(painter, area, has_art),
                }
            }
            // A vector document whose shape is known but whose first page has
            // not been rasterized yet: a blank page, letterboxed exactly where
            // the real one will land. It is on screen within a frame of the
            // open, and the page does not move when the pixels arrive (§6 M3).
            (None, None) if self.vector.is_some() => {
                if let Some(v) = &self.vector {
                    let (w, h) = v.nominal();
                    draw_blank_page(
                        painter,
                        area,
                        Vec2::new(w as f32, h as f32),
                        view,
                        x,
                        dismiss,
                    );
                }
            }
            // Nothing decoded yet. At rest the file name is the first frame
            // (§4.1); while anything is in motion — a slide, a drag, an
            // instant switch — text never stands in for a picture: the old
            // frame does, or a ghost slab at the file's own aspect.
            (None, None) => {
                let moving = standing_in || x != 0.0 || self.gestures.slide().is_some();
                // A password card stands in for the error view.
                if !moving && self.password.is_none() {
                    draw_first_frame(painter, area, &self.title(), self.error.as_deref());
                } else if !standing_in {
                    // No stand-in to pass: a landing file's warmed picture is
                    // adopted as the *placeholder* (`after_file_change`), which
                    // is the arm above this one.
                    if let Some(size) = self.doc_size(&self.path()) {
                        draw_ghost(painter, area, size, x, None);
                    }
                }
            }
        }

        // The annotations sit on the picture, under the chrome: they are part
        // of what is being looked at, not part of the app. In preview mode
        // they are already *in* the pixels, and painting them again would
        // double every stroke.
        if self.showing_edits() && !self.edits_are_baked() {
            if let (Some(mapping), Some(state)) = (self.mapping(area, now), &self.edit) {
                annotate::draw(painter, state, &mapping);
                // The crop rectangle and its scrim are editor furniture, not
                // part of the picture: only edit mode draws them — and the
                // straighten's grid and level line with them.
                if self.edit_mode {
                    let bounds = self.crop_bounds().unwrap_or_default();
                    crop::draw(painter, state, &mapping, &bounds, BG);
                    let full = self.edit_bounds().unwrap_or_default();
                    straighten::draw_overlay(painter, state, &mapping, full);
                }
            }
        }
        // The loupe, over the picture and its marks and under the chrome.
        self.draw_loupe(painter, area, now);

        // The form's unsaved answers, over the page and under the chrome —
        // §6 M8. The page's own raster already carries every answer that has
        // been *saved*, so this only ever draws what nobody has written to the
        // file yet, and only in view mode, where a form is read and answered.
        if !self.edit_mode {
            if let (Some(mapping), Some(view)) = (self.field_mapping(area, now), &self.vector) {
                let placed = ui::formfill::place(&mapping, view.info.fields_on(view.page));
                let (hot, warmth) = match self.field_hot {
                    Some(i) => (Some(i), self.field_hovers.hover(i)),
                    None => (None, 0.0),
                };
                let open = self
                    .field_entry
                    .as_ref()
                    .and_then(|entry| placed.iter().position(|p| p.field.index == entry.index));
                ui::formfill::draw(
                    painter,
                    &placed,
                    self.edit.as_ref().map(|s| &s.doc),
                    mapping.scale(),
                    hot,
                    warmth,
                    open,
                );
            }
        }

        // The selected text and find's matches, over the page and its fields.
        self.draw_text_marks(painter, area, now);

        // The document's own links, on the same terms and over the top: only
        // the one under the pointer is drawn, and only while it is warm
        // (`ui::links`). It goes after the fields because it is the layer the
        // pointer reaches last, and a hint plate belongs over everything it is
        // pointing at.
        if !self.edit_mode {
            if let (Some(mapping), Some(view)) = (self.field_mapping(area, now), &self.vector) {
                let placed = ui::links::place(&mapping, view.info.links_on(view.page));
                let (hot, warmth) = match self.link_hot {
                    Some(i) => (Some(i), self.link_hovers.hover(i)),
                    None => (None, 0.0),
                };
                ui::links::draw(painter, area, &placed, hot, warmth);
            }
        }

        if self.player.as_ref().is_some_and(|p| p.kind().is_some()) {
            let grab = ui::transport::Grab {
                scrubbing: self.scrub == Some(Scrub::Transport),
                down: pointer_down,
                overshoot: self.scrub_overshoot_at(now),
            };
            // The trim is drawn *into* the position bar rather than onto a
            // second timeline above it (§the one-instrument rule).
            //
            // Handed over in **preview mode too**, where it draws the
            // annotation lane and nothing else (`Marks::editing`): preview
            // mode already paints the annotations themselves over the frame,
            // so the timeline saying where they are is the same statement
            // twice rather than a new one.
            let marks = self
                .edit
                .as_ref()
                .filter(|state| {
                    self.edit_clip().is_some()
                        && (self.edit_mode
                            || (self.showing_edits() && !state.doc.annots.is_empty()))
                })
                .map(|state| (state.doc.clone(), state.pending_cut));
            // In edit mode the strip is the instrument, so it does not fade:
            // a timeline you are cutting must not go away because you stopped
            // moving the mouse to think.
            let edit_mode = self.edit_mode;
            let looping = self.looping;
            // The chapter notches are a *view* thing: in edit mode the track
            // is already carrying the trim, the cuts and the annotation lane,
            // and a fourth set of marks on it is clutter rather than help.
            // Two is the threshold — one chapter is the whole file, and a
            // notch at zero says nothing the left edge does not already say.
            let chapters = self.view_chapters();
            let show_chapters = !edit_mode && chapters.len() >= 2;
            if let Some(player) = &mut self.player {
                let mut state = player.state_at(now);
                state.looping = looping;
                let alpha = if edit_mode {
                    1.0
                } else {
                    player.strip_alpha(now)
                };
                let duration = state.duration_us.max(1) as f32;
                let ticks: Vec<f32> = if show_chapters {
                    chapters
                        .iter()
                        .map(|c| c.start_us as f32 / duration)
                        .filter(|f| *f > 0.0)
                        .collect()
                } else {
                    Vec::new()
                };
                self.transport_hits = ui::transport::draw(
                    painter,
                    area,
                    &state,
                    alpha,
                    pointer,
                    grab,
                    marks
                        .as_ref()
                        .map(|(doc, pending_cut)| ui::transport::Marks {
                            doc,
                            pending_cut: *pending_cut,
                            editing: edit_mode,
                        }),
                    &[],
                    &ticks,
                );
                // The chapter's name, in the slot a print's layer number uses.
                if show_chapters && alpha > 0.01 {
                    if let Some(i) = crate::chapters::current(&chapters, state.position_us) {
                        let title = crate::chapters::strip_title(&chapters[i].title, i + 1);
                        ui::transport::chapter_caption(painter, area, alpha, &title);
                    }
                }
            }
        }

        // **The print's own strip** (the review's third item) — the same
        // instrument, drawn from a different clock, with the layer boundaries
        // in the lane a clip keeps for its trim.
        if self.print_transport().is_some() {
            let grab = ui::transport::Grab {
                scrubbing: self.scrub == Some(Scrub::Transport),
                down: pointer_down,
                overshoot: self.scrub_overshoot_at(now),
            };
            let edit_mode = self.edit_mode;
            let looping = self.looping;
            if let Some(print) = self.model.as_ref().and_then(|v| v.print.as_ref()) {
                let alpha = if edit_mode {
                    1.0
                } else {
                    print.strip_alpha(now)
                };
                let layers = print.layer_fractions();
                let mut state = print.state();
                state.looping = looping;
                self.transport_hits = ui::transport::draw(
                    painter,
                    area,
                    &state,
                    alpha,
                    pointer,
                    grab,
                    None,
                    layers,
                    &[],
                );
                // The layer the head is on, over the strip. It is the print's
                // *timecode* — the number a person watching one is reading —
                // and the strip's own two labels are already the minutes.
                if alpha > 0.01 {
                    ui::transport::layer_caption(
                        painter,
                        area,
                        alpha,
                        print.layer() + 1,
                        print.layer_count(),
                    );
                }
            }
        }
    }

    /// The annotation-duration number, being typed into.
    ///
    /// A real `TextEdit`, like the rename field and the text annotation, for
    /// the same reason all three are: a caret, a selection and an IME are not
    /// worth hand-rolling. Its **plate and accent border are painted by the
    /// strip** (`ui::editbar::draw`), so the field lands inside the control's
    /// own box rather than as a second box over it; this only puts the digits
    /// and the caret in. Enter commits, Esc discards — both read off the
    /// widget's own response so they cannot fight the keymap, which is not
    /// listening anyway (`editing_duration`).
    fn draw_duration_field(&mut self, ui: &mut egui::Ui, area: egui::Rect) {
        if !self.editing_duration() {
            return;
        }
        // The layout is recomputed rather than threaded through: it is pure
        // arithmetic over `area` and the session, and borrowing it across the
        // mutable borrow below would be the only reason to hold on to it.
        let control = {
            let painter = ui.painter().clone();
            let Some(state) = &self.edit else { return };
            match ui::editbar::layout(area, state, &painter).duration {
                Some(r) => r,
                None => return,
            }
        };
        let Some(state) = &mut self.edit else { return };
        let Some(field) = &mut state.duration_field else {
            return;
        };
        let response = ui.put(
            control,
            egui::TextEdit::singleline(&mut field.text)
                .font(egui::FontId::proportional(11.5))
                .horizontal_align(egui::Align::Center)
                .vertical_align(egui::Align::Center)
                .margin(egui::Margin::ZERO)
                .frame(egui::Frame::NONE)
                .desired_width(f32::INFINITY),
        );
        if field.fresh {
            response.request_focus();
            // Opened with the whole number selected, so the first digit typed
            // replaces it — which is what "click the number and type 12"
            // means, and what every scrubbable field does.
            if let Some(mut s) = egui::TextEdit::load_state(ui.ctx(), response.id) {
                let n = field.text.chars().count();
                s.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(n),
                )));
                s.store(ui.ctx(), response.id);
            }
        }
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            state.close_duration_field(false);
            return;
        }
        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            state.close_duration_field(true);
            return;
        }
        // Focus lost some other way — a click elsewhere is handled by the
        // pointer layer, which commits; anything else keeps the keys landing
        // here rather than in a keymap that has already stood down.
        if response.lost_focus() {
            response.request_focus();
        }
    }

    /// A real widget, like the rename field and for the same reasons — but
    /// frameless and wearing the annotation's own font size and color, so
    /// what is being typed already looks like what will be saved rather than
    /// like a dialog box parked on the picture.
    fn draw_text_field(&mut self, ui: &mut egui::Ui, area: egui::Rect, now: Instant) {
        let Some(mapping) = self.mapping(area, now) else {
            return;
        };
        let Some(state) = &mut self.edit else { return };
        let Some(entry) = &mut state.text else { return };
        let at = mapping.to_screen(entry.at);
        // No upper clamp: the field draws the annotation, so a font size the
        // field disagreed with would be a note that changed size the moment it
        // was committed.
        let size = (entry.size * mapping.scale()).max(9.0);
        let color = entry.color;
        // **The box follows the string.** A fixed-width field scrolls once the
        // text outgrows it, and a scrolled field puts its caret somewhere the
        // annotation underneath it is not — which is what "typing nine
        // characters goes strange" was. Sized to the text plus a caret's worth
        // of room, it only ever scrolls when the words genuinely run out of
        // window.
        let (text_w, row_h) = annotate::text_extent(Some(ui.ctx()), &entry.text, size);
        let field = egui::Rect::from_min_size(
            at,
            egui::vec2(
                (text_w + size * 0.8)
                    .min(area.right() - at.x - 12.0)
                    .max(size * 0.8),
                row_h,
            ),
        );
        let response = ui.put(
            field,
            egui::TextEdit::singleline(&mut entry.text)
                // The same bold face the committed annotation wears, so what
                // is being typed already looks like what will be saved.
                .font(annotate::text_font(size))
                // …and in the same *place*: a margin here would offset every
                // letter from where the committed annotation draws it.
                .margin(egui::Margin::ZERO)
                .text_color(egui::Color32::from_rgba_unmultiplied(
                    color[0], color[1], color[2], color[3],
                ))
                // No plate behind it: what is being typed should already look
                // like the annotation, not like a dialog on the picture.
                .frame(egui::Frame::NONE)
                .desired_width(f32::INFINITY),
        );
        if entry.fresh {
            entry.fresh = false;
            response.request_focus();
        }
        // Esc and Enter both **land** the text — see `EditState::cancel`.
        // Esc is the one that also gets you out of edit mode on the next
        // press, which is the layering §5 describes.
        if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            annotate::commit_text(state);
            return;
        }
        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
            annotate::commit_text(state);
            return;
        }
        if response.lost_focus() {
            response.request_focus();
        }
    }

    /// Arm the click-landed flash for whatever state playback is in *now* —
    /// called after the toggle, so it reports rather than predicts.
    fn flash_play(&mut self, now: Instant) {
        let playing = self.player.as_ref().is_some_and(Player::is_playing);
        self.play_flash = Some((now, playing));
    }

    /// The flash a click on a video leaves behind: the glyph of what the click
    /// *did*, in the middle of the picture, growing and fading out.
    ///
    /// It says "play" when the click started it, because that is the state it
    /// put the clip into — the opposite of the transport button, which wears
    /// what pressing it *would* do. A confirmation reports; a control offers.
    fn draw_play_flash(&mut self, painter: &egui::Painter, area: egui::Rect, now: Instant) {
        let Some((at, playing)) = self.play_flash else {
            return;
        };
        let t = now.saturating_duration_since(at).as_secs_f32() / PLAY_FLASH.as_secs_f32();
        if t >= 1.0 {
            self.play_flash = None;
            return;
        }
        // Out-quad on both: the flash arrives at full size and leaves by
        // growing, which is what makes it read as expanding away from the
        // click rather than as a badge that faded.
        let ease = 1.0 - (1.0 - t) * (1.0 - t);
        let alpha = (1.0 - ease).clamp(0.0, 1.0);
        let radius = 30.0 + 16.0 * ease;
        let center = area.center();
        painter.circle_filled(
            center,
            radius,
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, (alpha * 120.0) as u8),
        );
        let ink = egui::Color32::from_rgba_unmultiplied(255, 255, 255, (alpha * 235.0) as u8);
        let r = radius * 0.36;
        if playing {
            // A play triangle, pointing the way it always does.
            painter.add(egui::Shape::convex_polygon(
                vec![
                    egui::pos2(center.x - r * 0.62, center.y - r),
                    egui::pos2(center.x + r * 0.86, center.y),
                    egui::pos2(center.x - r * 0.62, center.y + r),
                ],
                ink,
                egui::Stroke::NONE,
            ));
        } else {
            for dx in [-r * 0.62, r * 0.16] {
                painter.rect_filled(
                    egui::Rect::from_min_size(
                        egui::pos2(center.x + dx, center.y - r),
                        egui::vec2(r * 0.46, r * 2.0),
                    ),
                    egui::CornerRadius::same(1),
                    ink,
                );
            }
        }
    }

    fn draw_overlays(&mut self, ui: &mut egui::Ui, area: egui::Rect, now: Instant) {
        let painter = ui.painter().clone();

        // The dismiss hint, drawn straight off the live drop — so it arrives
        // with the drag, arms itself at the commit distance, and leaves with
        // the spring-back without needing any state of its own.
        ui::dismiss::draw(
            &painter,
            area,
            self.gestures.dismiss_offset(now),
            gesture::dismiss_distance(Vec2::new(area.width(), area.height())),
        );

        // The play/pause flash: proof the click landed, before the picture has
        // had time to be proof of anything.
        self.draw_play_flash(&painter, area, now);

        // The info bar, when `i` is on and there is room for it. Edit mode
        // takes the top of the window for the toolbar, so the bar stands down
        // there rather than switching itself off: coming back to preview mode
        // brings it back, because it was never turned off.
        let bar_up = self.info_bar_visible();
        if bar_up {
            // The facts belong to the file, and `tick_meta` has already asked
            // for them — off the navigation rather than off the draw, and out of
            // the worker's cache in the same frame when it has them.
            let (index, total) = (self.siblings.index(), self.siblings.len());
            // **And drawn even when it does not.** On a genuine cold miss the
            // bar is drawn from the file's *name* (`Meta::naming`) — which the
            // app holds without touching the disk — and the facts land into the
            // space to its right a frame later. The alternative is the strip
            // vanishing for a frame on every navigation, which is the flash this
            // whole two-halves arrangement was for and which asking earlier did
            // not fix on its own.
            let naming = self.meta.is_none().then(|| Meta::naming(&self.path()));
            if let Some(meta) = self.meta.as_ref().or(naming.as_ref()) {
                let bar = ui::info::draw_bar(&painter, area, meta, index, total);
                let raw = meta.dates().map(|(_, raw)| raw);
                match (&bar.overflow, self.pointer_pos) {
                    // A truncated bar reveals *all* of itself, the raw stamp
                    // included — anywhere on the strip, because the pointer
                    // that went looking has no way of knowing which field was
                    // cut.
                    (Some(over), Some(pos)) if bar.rect.contains(pos) => {
                        ui::info::draw_overflow(&painter, area, over, raw.as_deref());
                    }
                    // A bar that fits keeps the narrower promise it always
                    // made: the dates alone have a longer answer behind them.
                    _ => {
                        if let (Some(rect), Some(pos), Some(raw)) =
                            (bar.dates, self.pointer_pos, raw)
                        {
                            if rect.contains(pos) {
                                ui::info::draw_date_tooltip(&painter, rect, &raw);
                            }
                        }
                    }
                }
            }
        }

        // The long form of the same facts (`I`), which coexists with the bar:
        // it is drawn from whatever half of the `Meta` has landed, so it fills
        // in as the EXIF arrives rather than waiting for all of it.
        if self.details_visible() {
            if let Some(meta) = &self.meta {
                ui::details::draw(&painter, area, meta);
            }
        }

        // The bare position indicator, for when the bar is not up: it fades
        // out after a navigation. With the bar up it would be the same number
        // printed over itself.
        if !bar_up {
            let alpha = match self.navigated_at {
                // Hold, then go: full strength until the last POSITION_FADE of
                // the linger, and only then on its way out.
                Some(at) => {
                    let left = POSITION_LINGER.saturating_sub(now.duration_since(at));
                    (left.as_secs_f32() / POSITION_FADE.as_secs_f32()).clamp(0.0, 1.0)
                }
                None => 0.0,
            };
            ui::info::draw_position(
                &painter,
                area,
                self.siblings.index(),
                self.siblings.len(),
                alpha,
            );
        }
        // The zoom readout, in the opposite corner and on the same clock. It
        // draws with the bar up as well as without it: unlike the position, the
        // bar has no copy of this fact to stand down for.
        if let (Some((percent, _)), Some(at)) = (self.zoom_readout, self.zoom_shown_at) {
            let left = ZOOM_LINGER.saturating_sub(now.saturating_duration_since(at));
            let alpha = (left.as_secs_f32() / POSITION_FADE.as_secs_f32()).clamp(0.0, 1.0);
            let top = self.zoom_top(&painter, area, bar_up);
            ui::info::draw_zoom(&painter, area, percent, alpha, top);
        }
        // The page number, which is a **control** (§6 M7): drag it to turn
        // pages, click it to type one. In view mode as much as in edit mode —
        // turning pages is what you do to a document you are reading.
        if let Some((page, count)) = self.pages() {
            let warmth = self.hovers.hover(ui::editbar::Hit::Page);
            let typing = self.page_field.is_some();
            if let Some(rect) = ui::pagejump::draw(&painter, area, page, count, warmth, typing) {
                if !typing {
                    ui::pagejump::tooltip(ui.ctx(), rect, count);
                }
            }
        }

        // Edit-mode chrome, over the picture and its annotations but under the
        // toast — which is where the answer to "did it save?" belongs.
        if self.edit_mode {
            let ruler = self.ruler_shown();
            let bar_shown = self.editbar_shown();
            if let Some(state) = &self.edit {
                if bar_shown {
                    let bar = ui::editbar::layout(area, state, &painter);
                    ui::editbar::draw(&painter, &bar, state, &self.hovers);
                }
                // The crop tool's band, in the space the stage left for it
                // under the frame.
                if ruler {
                    let layout = self.band_layout(area);
                    straighten::draw_ruler(&painter, &layout, state, self.ruler_hot);
                }
                if state.grade_open {
                    // Restated: a histogram may have landed since the pointer
                    // was answered.
                    let source = self.grade_source();
                    self.grade_panel.set_source(source);
                    // Laid out in the whole window, not `area`: docked, the
                    // panel is the part of the window the stage is not.
                    self.grade_panel
                        .draw(ui.ctx(), &painter, self.window, state);
                }
            }
            if let Some(before) = self.before() {
                let key = self.keymap.binding_label(Command::GradeCompare);
                let label = ui::gradepanel::compare_label(before, key.as_deref());
                ui::gradepanel::draw_compare_pill(&painter, area, label);
            }
            self.draw_text_field(ui, area, now);
            self.draw_duration_field(ui, area);
        }

        // A clip's toast sits above the transport strip: that strip's position
        // bar is also the trim timeline, and "In at 0:02.4" printed across the
        // marks it is describing is the one place this toast cannot go.
        let lift = if self.has_transport() {
            ui::transport::rect(area).height() + ui::MARGIN
        } else {
            0.0
        };
        self.toasts.draw(&painter, area, now, lift);

        // The `s` chord card, over the picture and under everything modal: it
        // is a hint about a key that is half-pressed, and the moment anything
        // takes the keyboard whole there is no half-pressed key to hint about.
        if let Some((formats, options)) = self.chord_rows(now) {
            ui::chords::draw(&painter, area, &formats, &options);
        }

        self.draw_page_field(ui, area);
        if self.find.is_some() {
            self.draw_find(ui, area);
        }
        self.draw_field_editor(ui, area, now);
        // The combo's list, over everything on the page: a drop-down that
        // something else drew on top of would be a list you could not read.
        if let Some(menu) = &self.field_choices {
            ui::formfill::draw_choices(&painter, area, menu);
        }

        if self.saveas.is_some() {
            self.draw_save_as(ui, &painter, area);
        }

        if let Some(d) = &mut self.print_dialog {
            ui::printdialog::draw(ui, &painter, area, d, &self.hovers);
        }

        if self.sigpad.is_some() {
            self.draw_signature_pad(ui, &painter, area);
        }

        if self.help.open {
            self.help.scroll = ui::help::draw(&painter, area, &self.keymap, &mut self.help);
        }

        if self.password.is_some() {
            self.draw_password(ui, area);
        }

        if let Some(rename) = &mut self.rename {
            ui::rename::Rename::draw_scrim(&painter, area);
            match rename.draw(ui, area) {
                ui::rename::RenameOutcome::Pending => {}
                ui::rename::RenameOutcome::Canceled => self.rename = None,
                ui::rename::RenameOutcome::Commit(name) => self.commit_rename(name),
            }
        }

        // The context menu, over everything: it was opened *at* a point on
        // whatever is underneath, and anything that could cover it would be
        // covering the thing the menu is about.
        if let Some(menu) = &self.menu {
            ui::menu::draw(&painter, area, menu, &self.keymap);
        }
    }
}

impl ApplicationHandler<crate::Wake> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.gfx.is_none() {
            if let Err(e) = self.init_gfx(event_loop) {
                log::error!("{e}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        let Some(gfx) = &mut self.gfx else { return };
        let response = gfx.egui_state.on_window_event(&gfx.window, &event);
        // egui-winit asks for a frame after `RedrawRequested` too: each frame
        // would ask for the next, and the viewer would never be idle.
        if response.repaint && event != WindowEvent::RedrawRequested {
            gfx.request_redraw();
        }
        // The three chords egui-winit keeps for itself, handed back as keys
        // (`clipboard_key`).
        if let WindowEvent::KeyboardInput { event: key, .. } = &event {
            if key.state == winit::event::ElementState::Pressed {
                let modifiers = gfx.egui_state.egui_input().modifiers;
                if let Some(e) = clipboard_key(&key.logical_key, key.physical_key, modifiers) {
                    gfx.egui_state.egui_input_mut().events.push(e);
                    gfx.request_redraw();
                }
            }
        }
        match event {
            WindowEvent::CloseRequested => {
                self.request_quit();
                if let Some(gfx) = &self.gfx {
                    gfx.request_redraw();
                }
            }
            WindowEvent::Resized(size) => {
                gfx.resize(size.width, size.height);
                gfx.request_redraw();
            }
            WindowEvent::RedrawRequested => {
                // Shown again after being hidden: look at the disk now rather
                // than at the next poll.
                if std::mem::take(&mut self.hidden) {
                    self.watch.wake();
                }
                self.redraw(event_loop, true);
            }
            _ => {}
        }
    }

    /// A worker finished something. M1 discovered these by polling every 2 ms
    /// while a decode was in flight; M2 replaced that with this wakeup, so an
    /// idle viewer really is idle and a playing one is paced by its own frames.
    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: crate::Wake) {
        if self.poll_workers() {
            if let Some(gfx) = &self.gfx {
                gfx.request_redraw();
            }
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.poll_workers() {
            if let Some(gfx) = &self.gfx {
                gfx.request_redraw();
            }
        }
        // The disk is polled here, outside any frame, and a frame is asked
        // for only when the poll changed something.
        if self.tick_watch(Instant::now()) {
            if let Some(gfx) = &self.gfx {
                gfx.request_redraw();
            }
        }
        if self.repaint_at.is_some_and(|at| at <= Instant::now()) {
            self.repaint_at = None;
            if let Some(gfx) = &self.gfx {
                gfx.request_redraw();
            }
        }
        if self.overdue_at().is_some_and(|at| at <= Instant::now()) {
            // The compositor never asked for the frame: the window is hidden.
            self.hidden = true;
            self.redraw(event_loop, false);
        }
        event_loop.set_control_flow(match self.next_wake() {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }

    /// winit's last callback, and the only point where the Wayland connection
    /// is still alive — egui-winit's clipboard worker must be joined here, not
    /// when `run_app` drops us (the same SIGSEGV-at-quit delightvideo hit).
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        // The session's kept edits, written whatever the throttle says.
        self.store_close();
        // The controller thread and the cpal stream must go before the device
        // they were built from.
        if let Some(mut player) = self.player.take() {
            if let Some(gfx) = &mut self.gfx {
                player.close(&mut gfx.renderer);
            }
            player.shutdown();
        }
        self.anim = None;
        self.close_vector();
        self.close_grade();
        self.grade_preview = None;
        self.placeholder = None;
        self.image = None;
        self.outgoing = None;
        if let Some(gfx) = self.gfx.take() {
            drop(gfx.egui_state);
            drop(gfx.renderer);
            drop(gfx.surface);
            drop(gfx.queue);
            drop(gfx.device);
            drop(gfx.egui_ctx);
            drop(gfx.window);
        }
    }
}

/// A key press as the keymap reads it: the chord, and whether it is the
/// key's own repeat.
fn pressed_chord(e: &egui::Event) -> Option<(Chord, bool)> {
    match e {
        egui::Event::Key {
            key,
            pressed: true,
            repeat,
            modifiers,
            ..
        } => Some((
            Chord {
                mods: Mods::from_egui(*modifiers),
                key: *key,
            },
            *repeat,
        )),
        _ => None,
    }
}

/// **`Ctrl`+`c`, `v` and `x` never reach the keymap as keys.** egui-winit
/// reads them as the clipboard's own commands: it sends `Event::Copy`,
/// `Event::Cut` or (when the clipboard holds text) `Event::Paste` *instead of*
/// the key, whatever else is held — `Shift` included. So every binding on
/// those three letters with `Ctrl` was dead: the look's `Ctrl`+`Shift`+`c`/`v`
/// matched in the table and never fired, because no `Key::C` ever arrived to
/// be looked up. This is the key egui-winit would have sent, for the window
/// to put back beside the clipboard event: the same logical-then-physical
/// reading, the same modifiers.
fn clipboard_key(
    logical: &winit::keyboard::Key,
    physical: winit::keyboard::PhysicalKey,
    modifiers: egui::Modifiers,
) -> Option<egui::Event> {
    use winit::keyboard::{KeyCode, PhysicalKey};
    if !modifiers.command {
        return None;
    }
    let from_physical = match physical {
        PhysicalKey::Code(KeyCode::KeyC) => Some(egui::Key::C),
        PhysicalKey::Code(KeyCode::KeyV) => Some(egui::Key::V),
        PhysicalKey::Code(KeyCode::KeyX) => Some(egui::Key::X),
        _ => None,
    };
    let key = match logical {
        winit::keyboard::Key::Character(s) => egui::Key::from_name(s.as_str()),
        _ => None,
    }
    .or(from_physical)?;
    matches!(key, egui::Key::C | egui::Key::V | egui::Key::X).then_some(egui::Event::Key {
        key,
        physical_key: from_physical,
        pressed: true,
        repeat: false,
        modifiers,
    })
}

/// One still onto the GPU.
///
/// `ready` is the decode worker's own copy of these pixels: premultiplied, and
/// already fitted to the texture limit (`state::prepare_texture`). When there is
/// one — every still that came down the decode path — all that happens on this
/// thread is the handoff, which is what §item 3 was about: the premultiply of a
/// 24 MP photograph is ~20 ms and the Catmull-Rom shrink of an oversized one is
/// more, and neither of them belongs inside a frame.
///
/// It is still **re-checked** against the real limit rather than trusted. Most
/// GPUs allow 8192–16384 px a side, so a 4000×3000 photo goes up whole and zoom
/// is a bilinear magnify of real pixels; a worker that fitted to
/// `SAFE_MAX_SIDE` before the device existed could in principle have made
/// something this device cannot hold, and the fallback below is the answer.
fn upload(ctx: &egui::Context, name: &str, f: &Frame, ready: Option<egui::ColorImage>) -> Texture {
    let max = ctx.input(|i| i.max_texture_side).max(1) as u32;
    let image = ready
        .filter(|img| img.size[0] as u32 <= max && img.size[1] as u32 <= max)
        .unwrap_or_else(|| {
            let shrunk = crate::state::fit_within(f.width, f.height, &f.rgba, max);
            let (tw, th, pixels) = match &shrunk {
                Some(img) => (img.width(), img.height(), img.as_raw().as_slice()),
                None => (f.width, f.height, f.rgba.as_slice()),
            };
            egui::ColorImage::from_rgba_unmultiplied([tw as usize, th as usize], pixels)
        });
    let handle = ctx.load_texture(name, image, egui::TextureOptions::LINEAR);
    Texture {
        id: handle.id(),
        _handle: Some(handle),
        size: (f.width, f.height),
        orientation: f.orientation,
        user: Orientation::Normal,
    }
}

/// The notice up while a RAW is developed for edit mode.
const DEVELOPING: &str = "Developing…";

/// What the grade preview does when the picture is to be shown ungraded
/// (`App::rest_grade`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GradeRest {
    /// Stop drawing the graded texture, and keep the source upload, the
    /// target and the maps for the next look.
    Hide,
    /// Free all of it.
    Free,
    /// There is nothing to stop or free.
    Nothing,
}

/// [`GradeRest`] for a picture going ungraded. While the panel is open on the
/// file (`panel_here`), a neutral look is a slider passing through zero or a
/// reset on the way to the next try, and freeing the preview would mean
/// uploading a full-size source again on the next frame that moves: so it is
/// only hidden. The resources go when the panel closes, the file changes or
/// edit mode is left — each of which gets here, or to `close_grade`, with the
/// panel no longer open on it.
fn grade_rest(panel_here: bool, drawn: bool, holding: bool) -> GradeRest {
    match (panel_here, drawn, holding) {
        (true, true, _) => GradeRest::Hide,
        (true, false, _) => GradeRest::Nothing,
        (false, true, _) | (false, false, true) => GradeRest::Free,
        (false, false, false) => GradeRest::Nothing,
    }
}

/// The toast for a RAW the develop turned down, from its error. A refusal is
/// already a sentence about the file (`dlv_doc::cr2`), prefixed with the path,
/// which the toast — as wide as its message — has no room for; anything else
/// is a failure, and says that the preview is what edit mode is on instead.
fn undevelopable_reason(path: &Path, error: &str) -> String {
    let prefix = format!("{}: ", path.display());
    let why = error.strip_prefix(&prefix).unwrap_or(error);
    let mut out: String = match why.chars().next() {
        Some(first) => first.to_uppercase().chain(why.chars().skip(1)).collect(),
        None => "This RAW could not be developed".to_string(),
    };
    if !out.contains("preview") {
        out.push_str(" — editing the camera's preview");
    }
    out
}

/// The pre-decode frame: themed background plus the file name, so the window
/// is never an empty box (§4.1). An error replaces the subtitle.
fn draw_first_frame(painter: &egui::Painter, rect: egui::Rect, title: &str, error: Option<&str>) {
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        title,
        egui::FontId::proportional(15.0),
        egui::Color32::from_gray(150),
    );
    if let Some(e) = error {
        painter.text(
            rect.center() + egui::vec2(0.0, 22.0),
            egui::Align2::CENTER_CENTER,
            e,
            egui::FontId::proportional(12.0),
            egui::Color32::from_gray(105),
        );
    }
}

/// The corner the *empty* ghost slab is drawn with — the same 8 the app's own
/// plates use. A slab with a stand-in in it is drawn square instead: a stand-in
/// is a picture, and this is the one place in the viewer a picture could have
/// been given corners no other picture has.
const GHOST_CORNER: u8 = 8;

/// The shape a ghost slab should take, from the best thing known about the file:
/// what the library can say about the document itself, and failing that the
/// aspect of whatever stand-in was warmed for it.
///
/// `None` means **nothing is known**, and the answer to that is to draw nothing
/// at all: a slab at a guessed aspect is a wrong picture of the file's shape,
/// and it would move when the truth arrived.
fn ghost_size(doc: Option<Vec2>, thumb: Option<&Texture>) -> Option<Vec2> {
    doc.or_else(|| thumb.map(Texture::display_size))
        .filter(|s| s.x > 0.0 && s.y > 0.0)
}

/// A file with no pixels yet, standing in at its own aspect: a quiet slab a
/// step lighter than the background, exactly where the picture will land — with
/// the warm lane's thumbnail drawn inside it when there is one.
///
/// The thumbnail is the whole point of the slab where one exists: a small blurry
/// copy of the right picture reads as the file arriving, and an empty rectangle
/// reads as the app thinking. No spinner either way; the slab is already the
/// statement that something is coming.
fn draw_ghost(
    painter: &egui::Painter,
    rect: egui::Rect,
    content: Vec2,
    x_offset: f32,
    thumb: Option<&Texture>,
) {
    let fitted = gesture::fit_size(content, Vec2::new(rect.width(), rect.height()));
    if fitted.x <= 0.0 {
        return;
    }
    let center = rect.center() + egui::vec2(x_offset, 0.0);
    painter.with_clip_rect(rect).rect_filled(
        egui::Rect::from_center_size(center, egui::vec2(fitted.x, fitted.y)),
        if thumb.is_some() { 0 } else { GHOST_CORNER },
        egui::Color32::from_rgb(30, 30, 36),
    );
    // Under the same fit as the slab, so the two coincide when the stand-in is
    // the shape the document turned out to be — and letterbox inside it, over
    // the slab, when it is not.
    if let Some(tex) = thumb {
        draw_item(painter, rect, tex, View::FIT, x_offset, 0.0, 1.0, None);
    }
}

/// The page-shaped rectangle a vector document shows before its first raster
/// exists. Same fit, same transform, same place as the real page.
fn draw_blank_page(
    painter: &egui::Painter,
    rect: egui::Rect,
    content: Vec2,
    view: View,
    x_offset: f32,
    y_offset: f32,
) {
    let fitted = gesture::fit_size(content, Vec2::new(rect.width(), rect.height()));
    let size = egui::vec2(fitted.x * view.scale, fitted.y * view.scale);
    let center = rect.center() + egui::vec2(view.pan.x + x_offset, view.pan.y + y_offset);
    painter.with_clip_rect(rect).rect_filled(
        egui::Rect::from_center_size(center, size),
        0,
        egui::Color32::from_gray(236),
    );
}

/// Draw `tex` under the view transform: fitted inside `rect`, scaled about the
/// center, then panned. `x_offset` is the slide/handoff translation and
/// `y_offset` the dismiss drop, both in screen points.
#[allow(clippy::too_many_arguments)]
fn draw_item(
    painter: &egui::Painter,
    rect: egui::Rect,
    tex: &Texture,
    view: View,
    x_offset: f32,
    y_offset: f32,
    alpha: f32,
    crop: Option<dlv_doc::edit::Rect>,
) {
    draw_item_turned(
        painter,
        rect,
        tex,
        view,
        x_offset,
        y_offset,
        alpha,
        crop,
        Default::default(),
        false,
    );
}

/// The cells a side of a keystoned picture's mesh is cut into. A homography
/// does not survive a quad's two triangles, but over a cell this small the
/// straight-line interpolation between exact corners stays within a fifth of
/// a source pixel of the true map even at the ruler's very ends (±100 both
/// ways), so it holds at 1:1 as well as at fit. 4225 vertices, which is
/// nothing to draw.
const KEYSTONE_CELLS: usize = 64;

/// The geometry in hand on `state`: the crop tool's live straighten and
/// keystones while it is out, the document's otherwise.
fn geometry_in_hand(state: &EditState) -> dlv_doc::edit::Geometry {
    state
        .crop
        .as_ref()
        .map_or_else(|| state.doc.geometry(), |c| c.geometry())
}

/// [`draw_item`] with the picture straightened by `geometry` (the turn,
/// clockwise positive, and the keystones — `EditDoc::geometry`) inside the
/// window `crop`, which is then in the straightened grid. The quad stays the
/// window's rectangle on screen; what turns is where its four corners sample
/// — a turn is affine, and an affine map survives the two triangles of a
/// quad exactly, so this needs no shader of its own. A keystone is not
/// affine, so a keystoned picture is drawn as a mesh of
/// [`KEYSTONE_CELLS`]² cells instead, every vertex carrying its own exact UV.
///
/// `whole` is the crop tool's view of a corrected picture: `crop` is then the
/// outline's box, which overhangs the grid, and the picture is drawn to its
/// own edge inside it rather than sampled across the window
/// ([`push_outline_mesh`]) — nothing is drawn where there is no picture.
#[allow(clippy::too_many_arguments)]
fn draw_item_turned(
    painter: &egui::Painter,
    rect: egui::Rect,
    tex: &Texture,
    view: View,
    x_offset: f32,
    y_offset: f32,
    alpha: f32,
    crop: Option<dlv_doc::edit::Rect>,
    geometry: dlv_doc::edit::Geometry,
    whole: bool,
) {
    let display = tex.display_size();
    if display.x <= 0.0 || rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let whole = whole && !geometry.is_identity() && crop.is_some();
    let crop = match whole {
        true => crop,
        false => crop.map(|c| c.clamped_to(dlv_doc::edit::Rect::from_size(display.x, display.y))),
    };
    let placed = placed_rect(rect, display, view, x_offset, y_offset, crop);

    // Nothing outside the window needs tessellating — during a slide, half of
    // what is drawn is off screen by construction.
    if !placed.intersects(rect) {
        return;
    }

    let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
    let tint = egui::Color32::from_white_alpha(a);
    let mut mesh = egui::Mesh::with_texture(tex.id);
    let full = tex.display_size();
    let window = crop
        .filter(|c| c.width() >= 1.0 && c.height() >= 1.0)
        .unwrap_or(dlv_doc::edit::Rect::from_size(full.x, full.y));
    let turn = dlv_doc::edit::Straighten::of(geometry, full.x, full.y);
    if whole {
        push_outline_mesh(
            &mut mesh,
            placed,
            tex.effective(),
            tint,
            window,
            &turn,
            full,
        );
        painter.with_clip_rect(rect).add(egui::Shape::mesh(mesh));
        return;
    }
    if turn.is_projective() {
        push_keystoned_mesh(
            &mut mesh,
            placed,
            tex.effective(),
            tint,
            window,
            &turn,
            full,
        );
        painter.with_clip_rect(rect).add(egui::Shape::mesh(mesh));
        return;
    }
    // The window's corners in display order (LT, RT, RB, LB), taken back
    // through the straighten into the display grid and so into display UV.
    let corners = [
        (window.x0, window.y0),
        (window.x1, window.y0),
        (window.x1, window.y1),
        (window.x0, window.y1),
    ]
    .map(|(x, y)| {
        let p = match turn.is_identity() {
            true => dlv_doc::edit::Point::new(x, y),
            false => turn.to_display(dlv_doc::edit::Point::new(x, y)),
        };
        (p.x / full.x, p.y / full.y)
    });
    // The file's tag and the edit's rotation, as one transform — the same
    // composition `save::bake` makes on the way to a file (§6 M15).
    push_oriented_quad(&mut mesh, placed, tex.effective(), tint, corners);
    // Clip to the window so a zoomed or sliding image cannot paint over the
    // overlays' margins.
    painter.with_clip_rect(rect).add(egui::Shape::mesh(mesh));
}

/// What goes behind a picture that has transparency in it (§6 M12), cycled by
/// `b`.
///
/// **View state, never the file.** Nothing here is ever exported: a save of a
/// transparent picture keeps its alpha, and a save of a drawing keeps its
/// clear background. This is a question about *looking* — "is that white area
/// white, or is it a hole?" — and the checker is the answer every drawing tool
/// has given to it for thirty years, which is why it is where the cycle starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Background {
    #[default]
    Checker,
    White,
    Black,
    /// Nothing at all: the app's own ground, which is what everything opaque
    /// sits on and what a transparent picture used to sit on.
    Theme,
}

impl Background {
    pub fn next(self) -> Background {
        match self {
            Background::Checker => Background::White,
            Background::White => Background::Black,
            Background::Black => Background::Theme,
            Background::Theme => Background::Checker,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Background::Checker => "checker",
            Background::White => "white",
            Background::Black => "black",
            Background::Theme => "theme",
        }
    }
}

/// The side of one checker square, in screen points. Big enough to read as a
/// pattern rather than as noise, small enough that a 64 px icon shows several.
const CHECKER: f32 = 8.0;

/// Paint `bg` inside `rect`. The checker is drawn in the **screen's** grid
/// rather than the picture's, so zooming does not turn it into a moiré of
/// half-squares — it is a backdrop, not part of the picture.
fn draw_background(painter: &egui::Painter, area: egui::Rect, rect: egui::Rect, bg: Background) {
    let rect = rect.intersect(area);
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let painter = painter.with_clip_rect(rect);
    match bg {
        Background::Theme => {}
        Background::White => {
            painter.rect_filled(rect, 0, egui::Color32::WHITE);
        }
        Background::Black => {
            painter.rect_filled(rect, 0, egui::Color32::BLACK);
        }
        Background::Checker => {
            let light = egui::Color32::from_gray(200);
            let dark = egui::Color32::from_gray(160);
            painter.rect_filled(rect, 0, light);
            let x0 = (rect.left() / CHECKER).floor() as i32;
            let y0 = (rect.top() / CHECKER).floor() as i32;
            let x1 = (rect.right() / CHECKER).ceil() as i32;
            let y1 = (rect.bottom() / CHECKER).ceil() as i32;
            for gy in y0..y1 {
                for gx in x0..x1 {
                    if (gx + gy) % 2 == 0 {
                        continue;
                    }
                    painter.rect_filled(
                        egui::Rect::from_min_size(
                            egui::pos2(gx as f32 * CHECKER, gy as f32 * CHECKER),
                            egui::vec2(CHECKER, CHECKER),
                        ),
                        0,
                        dark,
                    );
                }
            }
        }
    }
}

/// Where a picture of `display` pixels lands on screen under the view
/// transform — fitted, scaled about the center, then panned.
///
/// Shared with [`draw_background`], which is the whole reason it is a function:
/// a backdrop drawn anywhere but exactly behind the picture is a border, and a
/// second copy of this arithmetic is a border waiting to happen.
///
/// A crop is drawn by shrinking the *content*, not by clipping the quad: the
/// crop is what is being looked at, so it is what gets fitted, zoomed and
/// panned — and `edit::Mapping` does the same arithmetic, which is why an
/// annotation lands on the same pixel before and after a crop.
fn placed_rect(
    area: egui::Rect,
    display: Vec2,
    view: View,
    x_offset: f32,
    y_offset: f32,
    crop: Option<dlv_doc::edit::Rect>,
) -> egui::Rect {
    let display = match crop {
        Some(c) if c.width() >= 1.0 && c.height() >= 1.0 => Vec2::new(c.width(), c.height()),
        _ => display,
    };
    let fitted = gesture::fit_size(display, Vec2::new(area.width(), area.height()));
    let size = egui::vec2(fitted.x * view.scale, fitted.y * view.scale);
    let center = area.center() + egui::vec2(view.pan.x + x_offset, view.pan.y + y_offset);
    egui::Rect::from_center_size(center, size)
}

/// A textured quad whose UVs carry the EXIF transform. Rotating the *sampling*
/// rather than the pixels is why `dlv-doc` never touches the buffer (§4.2).
///
/// `corners` are the part of the picture to show, in **display** UV and in
/// display order (LT, RT, RB, LB): the whole picture's corners for
/// everything, a crop's otherwise (§4.5), and a turned window's for a
/// straightened one — any parallelogram, since every map involved is affine.
/// M0's version was this with the window fixed at the whole picture, as a
/// table of four corners; the general case has to map an arbitrary corner, so
/// the table became `edit::display_uv_to_source` — which a unit test pins back
/// to the original table at exactly those four corners.
fn push_oriented_quad(
    mesh: &mut egui::Mesh,
    rect: egui::Rect,
    orientation: Orientation,
    color: egui::Color32,
    corners: [(f32, f32); 4],
) {
    use egui::pos2;

    // Each corner mapped to the source UV it samples.
    let uv = corners.map(|(u, v)| {
        let (su, sv) = crate::edit::display_uv_to_source(u, v, orientation);
        pos2(su, sv)
    });

    let idx = mesh.vertices.len() as u32;
    let corners = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
    ];
    for (pos, uv) in corners.into_iter().zip(uv) {
        mesh.vertices.push(egui::epaint::Vertex { pos, uv, color });
    }
    mesh.indices
        .extend_from_slice(&[idx, idx + 1, idx + 2, idx, idx + 2, idx + 3]);
}

/// A keystoned window as a grid of [`KEYSTONE_CELLS`]² cells over `rect`:
/// each vertex's grid point taken back through the keystone (`turn`) into the
/// display grid, and through the orientation into source UV — the per-corner
/// map [`push_oriented_quad`] makes, at every vertex.
fn push_keystoned_mesh(
    mesh: &mut egui::Mesh,
    rect: egui::Rect,
    orientation: Orientation,
    color: egui::Color32,
    window: dlv_doc::edit::Rect,
    turn: &dlv_doc::edit::Straighten,
    full: Vec2,
) {
    let n = KEYSTONE_CELLS;
    let base = mesh.vertices.len() as u32;
    for j in 0..=n {
        let fy = j as f32 / n as f32;
        for i in 0..=n {
            let fx = i as f32 / n as f32;
            let gx = window.x0 + fx * window.width();
            let gy = window.y0 + fy * window.height();
            let (dx, dy) = turn.to_display_f64(gx as f64, gy as f64);
            let (u, v) = crate::edit::display_uv_to_source(
                dx as f32 / full.x,
                dy as f32 / full.y,
                orientation,
            );
            mesh.vertices.push(egui::epaint::Vertex {
                pos: egui::pos2(
                    rect.left() + fx * rect.width(),
                    rect.top() + fy * rect.height(),
                ),
                uv: egui::pos2(u, v),
                color,
            });
        }
    }
    let row = (n + 1) as u32;
    for j in 0..n as u32 {
        for i in 0..n as u32 {
            let a = base + j * row + i;
            mesh.indices
                .extend_from_slice(&[a, a + 1, a + row + 1, a, a + row + 1, a + row]);
        }
    }
}

/// The whole corrected picture over `rect`, the screen rectangle of `window`
/// — the outline's box in the straightened grid: a mesh cut across the
/// **display** grid rather than across the window, each vertex's display
/// point carried forward through `turn` into the grid and so onto the screen,
/// and sampling exactly its own UV.
///
/// Cut this way the mesh is the picture and nothing else: its border
/// vertices are on the outline's four edges and the lines between them are
/// those edges, so it stops exactly where the crop overlay's blank begins,
/// and no texel is ever stretched across the blank past the picture's edge.
/// A turn is affine and takes one cell; a keystone takes
/// [`KEYSTONE_CELLS`]² of them, small enough for straight lines between
/// exact vertices, as [`push_keystoned_mesh`]'s are.
fn push_outline_mesh(
    mesh: &mut egui::Mesh,
    rect: egui::Rect,
    orientation: Orientation,
    color: egui::Color32,
    window: dlv_doc::edit::Rect,
    turn: &dlv_doc::edit::Straighten,
    full: Vec2,
) {
    let n = if turn.is_projective() {
        KEYSTONE_CELLS
    } else {
        1
    };
    let base = mesh.vertices.len() as u32;
    let (kx, ky) = (
        rect.width() as f64 / window.width().max(1e-6) as f64,
        rect.height() as f64 / window.height().max(1e-6) as f64,
    );
    for j in 0..=n {
        let v = j as f32 / n as f32;
        for i in 0..=n {
            let u = i as f32 / n as f32;
            let (gx, gy) = turn.to_straight_f64(u as f64 * full.x as f64, v as f64 * full.y as f64);
            let (su, sv) = crate::edit::display_uv_to_source(u, v, orientation);
            mesh.vertices.push(egui::epaint::Vertex {
                pos: egui::pos2(
                    rect.left() + ((gx - window.x0 as f64) * kx) as f32,
                    rect.top() + ((gy - window.y0 as f64) * ky) as f32,
                ),
                uv: egui::pos2(su, sv),
                color,
            });
        }
    }
    let row = (n + 1) as u32;
    for j in 0..n as u32 {
        for i in 0..n as u32 {
            let a = base + j * row + i;
            mesh.indices
                .extend_from_slice(&[a, a + 1, a + row + 1, a, a + row + 1, a + row]);
        }
    }
}

/// The scale a drawing is rendered at for paper: enough that its long edge
/// covers the long edge of an A4 sheet at 300 dpi, since it is about to be
/// fitted to one — and never past what the rasterizer will make
/// (`MAX_RASTER_SIDE`) or the export's own 16× ceiling.
///
/// `size` is the region that will be rendered, in the drawing's own units.
/// Save-as's 2× default is a size for a screen: a 64-point icon printed at it
/// is 128 pixels stretched across a page.
fn print_scale(size: Option<(f32, f32)>) -> u32 {
    /// A4's long edge, 297 mm, at 300 dpi — the longer of the two sheets
    /// nearly every printer is loaded with, so Letter is covered too.
    const LONG_EDGE_PX: f32 = 3508.0;
    let (w, h) = size.unwrap_or((1.0, 1.0));
    let long = w.max(h).max(1.0);
    let ceiling = (dlv_doc::vector::MAX_RASTER_SIDE as f32 / long)
        .floor()
        .clamp(1.0, 16.0);
    (LONG_EDGE_PX / long).ceil().clamp(1.0, ceiling) as u32
}

#[cfg(test)]
mod snapshot;

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::save::SaveRoute;
    use super::*;

    /// The pipette's click goes through the same mapping an annotation does:
    /// from the screen, through the crop window, back through the turn to the
    /// source pixel under it — and off the picture it reads nothing.
    #[test]
    fn a_pipette_click_lands_on_the_source_pixel_under_it() {
        use dlv_doc::edit::Point;
        // Upright: the display grid is the source grid.
        assert_eq!(
            display_to_source(Point::new(3.5, 1.5), 4, 2, Orientation::Normal),
            Some((3, 1))
        );
        // A quarter turn: a 4 × 2 source shows as 2 × 4, and the display's
        // top-left is the source's bottom-left, its top-right the source's
        // top-left.
        assert_eq!(
            display_to_source(Point::new(0.5, 0.5), 4, 2, Orientation::Rotate90),
            Some((0, 1))
        );
        assert_eq!(
            display_to_source(Point::new(1.5, 0.5), 4, 2, Orientation::Rotate90),
            Some((0, 0))
        );
        assert_eq!(
            display_to_source(Point::new(1.5, 3.5), 4, 2, Orientation::Rotate90),
            Some((3, 0))
        );
        // Off the display grid: nothing.
        for p in [
            Point::new(-0.1, 1.0),
            Point::new(2.0, 1.0),
            Point::new(1.0, 4.0),
        ] {
            assert_eq!(
                display_to_source(p, 4, 2, Orientation::Rotate90),
                None,
                "{p:?}"
            );
        }
        // A user's half turn on top of the file's own quarter turn: the
        // composition the drawn quad uses.
        let both = Orientation::Rotate90.then(Orientation::Rotate180);
        assert_eq!(
            display_to_source(Point::new(0.5, 0.5), 4, 2, both),
            Some((3, 0))
        );

        // Through a crop: a 400 × 200 source turned a quarter is 200 × 400,
        // cropped to (50, 100)–(150, 300) and drawn at 1 pt a pixel.
        let mapping = crate::edit::Mapping {
            screen: egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(100.0, 200.0)),
            content: dlv_doc::edit::Rect {
                x0: 50.0,
                y0: 100.0,
                x1: 150.0,
                y1: 300.0,
            },
        };
        let at = mapping.to_image(egui::pos2(10.5, 20.5));
        assert_eq!((at.x, at.y), (60.5, 120.5));
        // Display (60.5, 120.5) under a quarter turn is source (120.5,
        // 200 − 60.5).
        assert_eq!(
            display_to_source(at, 400, 200, Orientation::Rotate90),
            Some((120, 139))
        );
    }

    /// On a straightened picture a click goes from the screen into the
    /// straightened grid (the mapping), back through the turn into the display
    /// grid, and back through the orientation to the source pixel — and a
    /// source pixel sent the other way lands where it was clicked. At every
    /// angle and through keystones, through a turn and a mirror — the map the
    /// pipette and the loupe read the picture through.
    #[test]
    fn a_point_round_trips_between_the_screen_and_the_source_through_a_straighten() {
        use dlv_doc::edit::{Geometry, Point, Straighten};
        let (w, h) = (400u32, 300u32);
        let area = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(875.0, 600.0));
        for o in [
            Orientation::Normal,
            Orientation::Rotate90,
            Orientation::FlipH,
            Orientation::Transverse,
        ] {
            let (dw, dh) = o.apply_to_size(w, h);
            let keyed = |degrees, vertical, horizontal| Geometry {
                degrees,
                vertical,
                horizontal,
            };
            for g in [
                keyed(0.0, 0.0, 0.0),
                keyed(3.0, 0.0, 0.0),
                keyed(-7.5, 0.0, 0.0),
                keyed(45.0, 0.0, 0.0),
                keyed(0.0, 40.0, 0.0),
                keyed(3.0, 25.0, -30.0),
                keyed(-10.0, -60.0, 45.0),
            ] {
                let deg = g.degrees;
                let turn = Straighten::of(g, dw as f32, dh as f32);
                let frame = turn.frame();
                let mapping = Mapping::new(area, frame, View::FIT, egui::Vec2::ZERO);
                let mut checked = 0;
                for (sx, sy) in [
                    (200u32, 150u32),
                    (120, 90),
                    (290, 200),
                    (260, 70),
                    (150, 230),
                ] {
                    // Source pixel center → display grid, by the orientation's
                    // own forward map (its inverse's `source_uv`).
                    let (u, v) = o
                        .inverse()
                        .source_uv((sx as f32 + 0.5) / w as f32, (sy as f32 + 0.5) / h as f32);
                    let shown = turn.to_straight(Point::new(u * dw as f32, v * dh as f32));
                    if !frame.contains(shown) {
                        continue;
                    }
                    checked += 1;
                    let screen = mapping.to_screen(shown);
                    let back = turn.to_display(mapping.to_image(screen));
                    assert_eq!(
                        display_to_source(back, w, h, o),
                        Some((sx, sy)),
                        "{o:?} at {deg}° {g:?}: ({sx}, {sy}) came back elsewhere"
                    );
                }
                assert!(
                    checked >= 3,
                    "{o:?} at {g:?}: only {checked} points in the frame"
                );
            }
        }
    }

    /// A keystoned picture is drawn as a mesh whose every vertex samples
    /// exactly where the keystone says, and whose cells are small enough
    /// that the straight line between two vertices stays near the true map:
    /// within half a source pixel at the ruler's ends, and closer still at an
    /// everyday keystone.
    #[test]
    fn a_keystoned_picture_is_a_mesh_of_exact_vertices() {
        use dlv_doc::edit::{Geometry, Straighten};
        let full = Vec2::new(6000.0, 4000.0);
        for (g, bound) in [
            (
                Geometry {
                    vertical: 100.0,
                    ..Geometry::default()
                },
                0.5,
            ),
            (
                Geometry {
                    degrees: -20.0,
                    vertical: -100.0,
                    horizontal: 100.0,
                },
                0.5,
            ),
            (
                Geometry {
                    degrees: 3.0,
                    vertical: 30.0,
                    horizontal: -20.0,
                },
                0.15,
            ),
        ] {
            let turn = Straighten::of(g, full.x, full.y);
            let window = turn.frame();
            let rect = egui::Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(600.0, 400.0));
            let mut mesh = egui::Mesh::default();
            push_keystoned_mesh(
                &mut mesh,
                rect,
                Orientation::Normal,
                egui::Color32::WHITE,
                window,
                &turn,
                full,
            );
            let n = KEYSTONE_CELLS + 1;
            assert_eq!(mesh.vertices.len(), n * n);
            assert_eq!(mesh.indices.len(), KEYSTONE_CELLS * KEYSTONE_CELLS * 6);
            let first = mesh.vertices[0];
            let last = mesh.vertices[n * n - 1];
            assert_eq!(
                (first.pos, last.pos),
                (rect.left_top(), rect.right_bottom())
            );
            let (dx, dy) = turn.to_display_f64(window.x1 as f64, window.y1 as f64);
            assert!(
                (last.uv.x - dx as f32 / full.x).abs() < 1e-5
                    && (last.uv.y - dy as f32 / full.y).abs() < 1e-5
            );
            // The middle of every cell, interpolated from its corners, against
            // the true map.
            let mut worst = 0.0f64;
            for j in 0..KEYSTONE_CELLS {
                for i in 0..KEYSTONE_CELLS {
                    let v = |a: usize, b: usize| mesh.vertices[(j + b) * n + i + a].uv;
                    let (a, b, c, d) = (v(0, 0), v(1, 0), v(0, 1), v(1, 1));
                    let mid_uv = ((a.x + b.x + c.x + d.x) / 4.0, (a.y + b.y + c.y + d.y) / 4.0);
                    let gx = window.x0 + (i as f32 + 0.5) / KEYSTONE_CELLS as f32 * window.width();
                    let gy = window.y0 + (j as f32 + 0.5) / KEYSTONE_CELLS as f32 * window.height();
                    let (tx, ty) = turn.to_display_f64(gx as f64, gy as f64);
                    let ex = (mid_uv.0 as f64 * full.x as f64 - tx).abs();
                    let ey = (mid_uv.1 as f64 * full.y as f64 - ty).abs();
                    worst = worst.max(ex.max(ey));
                }
            }
            // In source pixels, so it holds at 1:1 as well as at fit.
            assert!(worst < bound, "{g:?}: {worst} source px");
        }
    }

    /// With the crop tool in hand a corrected picture is drawn whole, in the
    /// outline's box: the mesh's corners are the outline's, every vertex is
    /// inside the box and samples its own display point, and a click
    /// anywhere on the picture goes back to the source pixel under it.
    #[test]
    fn the_crop_tool_draws_the_whole_corrected_picture() {
        use dlv_doc::edit::{Geometry, Point, Straighten};
        let (w, h) = (400u32, 300u32);
        let full = Vec2::new(w as f32, h as f32);
        let area = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(875.0, 600.0));
        for g in [
            Geometry::rotation(10.0),
            Geometry {
                vertical: 60.0,
                ..Geometry::default()
            },
            Geometry {
                degrees: -7.0,
                vertical: 40.0,
                horizontal: -30.0,
            },
        ] {
            let turn = Straighten::of(g, full.x, full.y);
            let outline = turn.outline();
            let window = outline.bounds();
            let mapping = Mapping::new(area, window, View::FIT, egui::Vec2::ZERO);
            let placed = placed_rect(area, full, View::FIT, 0.0, 0.0, Some(window));
            assert!(
                (placed.min - mapping.screen.min).length() < 1e-3
                    && (placed.max - mapping.screen.max).length() < 1e-3
            );
            let mut mesh = egui::Mesh::default();
            push_outline_mesh(
                &mut mesh,
                placed,
                Orientation::Normal,
                egui::Color32::WHITE,
                window,
                &turn,
                full,
            );
            let n = if turn.is_projective() {
                KEYSTONE_CELLS + 1
            } else {
                2
            };
            assert_eq!(mesh.vertices.len(), n * n, "{g:?}");
            for (k, &(x, y)) in [0, n - 1, n * n - 1, n * (n - 1)]
                .iter()
                .zip(outline.corners.iter())
            {
                let want = mapping.to_screen(Point::new(x as f32, y as f32));
                assert!(
                    (mesh.vertices[*k].pos - want).length() < 1e-2,
                    "{g:?}: corner {k}"
                );
            }
            for v in &mesh.vertices {
                assert!(
                    placed.expand(1e-2).contains(v.pos),
                    "{g:?}: {v:?} past the box"
                );
                assert!((0.0..=1.0).contains(&v.uv.x) && (0.0..=1.0).contains(&v.uv.y));
            }
            // Screen → grid → display → source, through the box.
            let mut checked = 0;
            for (sx, sy) in [(2u32, 3u32), (200, 150), (390, 10), (15, 290), (300, 240)] {
                let shown = turn.to_straight(Point::new(sx as f32 + 0.5, sy as f32 + 0.5));
                let screen = mapping.to_screen(shown);
                assert!(
                    mapping.screen.expand(1e-2).contains(screen),
                    "{g:?}: ({sx}, {sy}) off the stage"
                );
                let back = turn.to_display(mapping.to_image(screen));
                assert_eq!(
                    display_to_source(back, w, h, Orientation::Normal),
                    Some((sx, sy)),
                    "{g:?}"
                );
                checked += 1;
            }
            assert_eq!(checked, 5, "every corner of the source is on screen");
            // The blank in a corner of the box reads nothing.
            let corner = [
                (window.x0 + 1.0, window.y0 + 1.0),
                (window.x1 - 1.0, window.y0 + 1.0),
                (window.x1 - 1.0, window.y1 - 1.0),
                (window.x0 + 1.0, window.y1 - 1.0),
            ]
            .into_iter()
            .find(|&(x, y)| !outline.contains(x as f64, y as f64))
            .expect("a blank corner");
            let blank = mapping.to_screen(Point::new(corner.0, corner.1));
            let off = turn.to_display(mapping.to_image(blank));
            assert_eq!(
                display_to_source(off, w, h, Orientation::Normal),
                None,
                "{g:?}"
            );
        }
    }

    /// A drawing prints at paper resolution, not at Save-as's screen one —
    /// and a big one is never scaled past what the rasterizer will make.
    #[test]
    fn a_drawing_is_rendered_big_enough_for_paper() {
        // An icon: as far as the export goes.
        assert_eq!(print_scale(Some((64.0, 64.0))), 16);
        // A 1000-unit drawing covers 3508 px at 4×.
        assert_eq!(print_scale(Some((1000.0, 600.0))), 4);
        // 3000 units would want 2×, and 2× is 6000 — under the limit.
        assert_eq!(print_scale(Some((3000.0, 100.0))), 2);
        // 5000 units at 2× is past 8192, so 1× it is.
        assert_eq!(print_scale(Some((5000.0, 5000.0))), 1);
        assert_eq!(print_scale(None), 16);
    }

    /// A texture handle-free stand-in, for the sizing arithmetic that never
    /// touches the GPU.
    fn sized(width: u32, height: u32) -> Texture {
        Texture {
            _handle: None,
            id: egui::TextureId::default(),
            size: (width, height),
            orientation: Orientation::Normal,
            user: Orientation::Normal,
        }
    }

    /// **A ghost slab is only ever drawn at a shape somebody knows.** What the
    /// library can say about the document wins, because it is about the file
    /// rather than about a thumbnail of it; the warmed stand-in's own aspect is
    /// the fallback; and when nothing at all is known the answer is to draw
    /// nothing, not to guess an aspect that would move when the truth landed.
    #[test]
    fn a_ghost_takes_the_shape_the_library_knows_and_otherwise_the_thumbnails() {
        let thumb = sized(160, 90);
        let probed = Vec2::new(1920.0, 1080.0);
        assert_eq!(ghost_size(Some(probed), Some(&thumb)), Some(probed));
        assert_eq!(ghost_size(Some(probed), None), Some(probed));
        assert_eq!(
            ghost_size(None, Some(&thumb)),
            Some(Vec2::new(160.0, 90.0)),
            "the thumbnail's aspect is still the file's aspect"
        );
        assert_eq!(ghost_size(None, None), None, "nothing known: draw nothing");
        // A degenerate size is nothing known either — `fit_size` would divide by
        // it, and a zero-width slab is not a stand-in for anything.
        assert_eq!(ghost_size(Some(Vec2::new(0.0, 100.0)), None), None);
        assert_eq!(ghost_size(None, Some(&sized(0, 0))), None);
    }

    /// **Every `s` chord is a save**, and the eight that name a format are
    /// exactly the eight the Save-as card's own picker knows those names for.
    /// The two lists are separate — one is a keymap, the other is a dialog —
    /// and this is what stops them drifting apart in silence.
    #[test]
    fn every_save_chord_writes_something_and_the_formats_are_the_cards_own() {
        for (_, cmd) in crate::keymap::SAVE_CHORDS {
            assert!(
                is_export(*cmd)
                    || matches!(*cmd, Command::Save | Command::SaveFrame | Command::SaveAs),
                "{} is bound to `s` and saves nothing",
                cmd.name()
            );
        }
        // A still offers png/jpeg/avif and nothing else, which is why `s g`
        // and `s v` are not on a photograph's card (`export_name` is what
        // asks, and this is the answer it gets).
        let offered = |mut d: ui::saveas::SaveAs, cmd: Command| {
            export_names(cmd).iter().any(|name| d.select(name))
        };
        let still = || ui::saveas::SaveAs::still(dlv_doc::save::Format::Png);
        for cmd in [Command::ExportPng, Command::ExportJpeg, Command::ExportAvif] {
            assert!(offered(still(), cmd), "a still should offer {}", cmd.name());
        }
        for cmd in [
            Command::ExportGif,
            Command::ExportMp4,
            Command::ExportWeb,
            Command::ExportPdf,
            Command::ExportSvg,
        ] {
            assert!(
                !offered(still(), cmd),
                "a still cannot produce {}",
                cmd.name()
            );
        }
        // …and `s w` is one chord with two spellings: an animation answers it
        // with WebP, a clip with WebM.
        let mut anim = ui::saveas::SaveAs::animation(dlv_doc::AnimFormat::Gif);
        assert!(anim.select("webp"));
        let mut clip = ui::saveas::SaveAs::clip(
            ui::saveas::Media::Video,
            crate::videoexport::Container::Mp4,
            true,
        );
        assert!(!clip.select("webp"), "a clip has no webp");
        assert!(clip.select("webm"));
    }

    /// `Ctrl`+`Shift`+`c` as winit delivers it — the shifted letter, a
    /// capital, with the C key under it — reaches the keymap as the look's
    /// copy, through the key the window puts back beside egui-winit's
    /// `Event::Copy` and the same chord reading `route_keys` does. With the
    /// panel open the plain pair is the look's too; without it, plain
    /// `Ctrl`+`c` is what it was.
    #[test]
    fn the_look_chords_reach_the_keymap_as_the_window_delivers_them() {
        use winit::keyboard::{Key, KeyCode, PhysicalKey};
        let km = Keymap::default_bindings();
        let ctrl = |shift: bool| egui::Modifiers {
            ctrl: true,
            shift,
            command: true,
            ..egui::Modifiers::NONE
        };
        let chord = |letter: &str, code: KeyCode, shift: bool| {
            let e = clipboard_key(
                &Key::Character(letter.into()),
                PhysicalKey::Code(code),
                ctrl(shift),
            )
            .expect("the key handed back");
            pressed_chord(&e).expect("a press").0
        };
        let view = [Context::View, Context::Global];
        let edit = [Context::Edit, Context::View, Context::Global];
        let grade = [
            Context::Grade,
            Context::Edit,
            Context::View,
            Context::Global,
        ];
        for contexts in [&view[..], &edit[..], &grade[..]] {
            assert_eq!(
                km.lookup(contexts, &[], chord("C", KeyCode::KeyC, true)),
                Lookup::Match(Command::CopyLook)
            );
            assert_eq!(
                km.lookup(contexts, &[], chord("V", KeyCode::KeyV, true)),
                Lookup::Match(Command::PasteLook)
            );
        }
        assert_eq!(
            km.lookup(&grade, &[], chord("c", KeyCode::KeyC, false)),
            Lookup::Match(Command::CopyLook)
        );
        assert_eq!(
            km.lookup(&grade, &[], chord("v", KeyCode::KeyV, false)),
            Lookup::Match(Command::PasteLook)
        );
        assert_eq!(
            km.lookup(&edit, &[], chord("c", KeyCode::KeyC, false)),
            Lookup::Match(Command::CopyQuit)
        );
        // A layout without Latin letters: the physical key is the fallback,
        // as it is in egui-winit.
        let e = clipboard_key(
            &Key::Character("с".into()),
            PhysicalKey::Code(KeyCode::KeyC),
            ctrl(true),
        )
        .expect("the physical C");
        assert_eq!(pressed_chord(&e).map(|(c, _)| c.key), Some(egui::Key::C));
        // Anything else egui-winit already sends as a key, and nothing is
        // added for it.
        assert!(clipboard_key(
            &Key::Character("z".into()),
            PhysicalKey::Code(KeyCode::KeyZ),
            ctrl(false)
        )
        .is_none());
        assert!(clipboard_key(
            &Key::Character("c".into()),
            PhysicalKey::Code(KeyCode::KeyC),
            egui::Modifiers::NONE
        )
        .is_none());
    }

    /// Through a neutral look with the panel open the grade preview is only
    /// not drawn — a slider passing zero keeps its upload — and it is freed
    /// once the panel is not open on the file; with nothing held, nothing
    /// happens at all.
    #[test]
    fn a_neutral_look_with_the_panel_open_keeps_the_preview() {
        assert_eq!(grade_rest(true, true, true), GradeRest::Hide);
        assert_eq!(
            grade_rest(true, false, true),
            GradeRest::Nothing,
            "hidden already, and kept"
        );
        assert_eq!(
            grade_rest(false, false, true),
            GradeRest::Free,
            "the panel closed on it"
        );
        assert_eq!(grade_rest(false, true, true), GradeRest::Free);
        assert_eq!(
            grade_rest(false, false, false),
            GradeRest::Nothing,
            "the fast path is free"
        );
    }

    /// The regression test for the M6 routing bug: every kind of document goes
    /// to the save path it actually wants, and — the part that broke — an
    /// §6 M12: `b` walks one way round a four-state cycle and comes back to
    /// where it started, and the checker is where it starts — the answer every
    /// drawing tool has given to "is that white or is it a hole".
    #[test]
    fn the_background_cycles_once_round_and_starts_on_the_checker() {
        assert_eq!(Background::default(), Background::Checker);
        let mut bg = Background::default();
        let mut seen = vec![bg];
        for _ in 0..3 {
            bg = bg.next();
            assert!(!seen.contains(&bg), "{bg:?} came round twice");
            seen.push(bg);
        }
        assert_eq!(bg.next(), Background::Checker, "and back to the start");
        assert_eq!(
            seen,
            vec![
                Background::Checker,
                Background::White,
                Background::Black,
                Background::Theme
            ],
            "§6 M12 names the order"
        );
        for bg in seen {
            assert!(!bg.label().is_empty());
        }
    }

    /// **An open card owns the pointer wholesale** (2026-08-08, from Brian's
    /// testing): dragging the Save-as card's resolution slider over a 3D model
    /// also orbited the model behind it.
    ///
    /// The reason is worth pinning here rather than in a comment. A card used to
    /// stop a drag by *claiming* it — `edit_pointer` returns true, and the
    /// gesture machine is asked only when nothing claimed it — which works for
    /// every layer that runs after it and for none of the layers that run
    /// before. `model_pointer` runs before, deliberately (it has to beat the
    /// gesture machine to the drag, §6 M11), and so do the page number, the form
    /// fields and the print strip. So the gate is decided once, above all of
    /// them, and this test is the tripwire for putting a layer back on the wrong
    /// side of it.
    #[test]
    fn an_open_card_owns_the_pointer_and_the_view_layers_never_see_it() {
        // Nothing up: the orbit, the scrubber and the gesture machine get their
        // usual turn.
        let open = PointerOwner::of(false, false);
        assert_eq!(open, PointerOwner::View);
        assert!(open.reaches_view());
        assert!(!open.blocks_all());

        // A card up — Save-as, the signature pad, the rename field, the
        // unsaved-edits confirm. The card layer still answers (that is where
        // the slider lives); nothing under it does.
        let card = PointerOwner::of(false, true);
        assert_eq!(card, PointerOwner::Card);
        assert!(
            !card.reaches_view(),
            "the orbit camera must not turn behind an open card"
        );
        assert!(
            !card.blocks_all(),
            "and the card's own slider must still get the drag"
        );

        // The help sheet and the right-click menu are scrims: not even the card
        // layer reads the pointer under one.
        let blocked = PointerOwner::of(true, false);
        assert_eq!(blocked, PointerOwner::Blocked);
        assert!(!blocked.reaches_view() && blocked.blocks_all());
        // A sheet over a card is still a sheet.
        assert_eq!(PointerOwner::of(true, true), PointerOwner::Blocked);
    }

    /// A drawing's marks are read out of a file that changes underneath the
    /// viewer, so what is watched is a stamp rather than a hash — and it has
    /// to notice both halves of it (§6 M12).
    #[test]
    fn a_file_stamp_moves_when_the_file_does() {
        let dir = tempfile::tempdir().expect("tmp");
        let path = dir.path().join("icon.svg");
        assert_eq!(
            crate::state::file_stamp(&path),
            None,
            "a file that is not there has no stamp"
        );
        std::fs::write(&path, "<svg/>").expect("write");
        let first = crate::state::file_stamp(&path).expect("a stamp");
        std::fs::write(&path, "<svg></svg>").expect("rewrite");
        let second = crate::state::file_stamp(&path).expect("a stamp");
        assert_ne!(
            first, second,
            "a rewrite that changed the length was missed"
        );
        assert_eq!(
            second,
            crate::state::file_stamp(&path).expect("a stamp"),
            "and it is stable"
        );
    }

    /// An **annotation-only** edit — no grade, no crop — is dirty and does
    /// reach the bake. This is the shape the driven M6 verification missed:
    /// every one of its runs carried a grade too, so a routing failure that
    /// dropped the whole document looked the same as a working save.
    #[test]
    fn an_annotation_alone_is_a_real_edit_on_an_animated_still() {
        use dlv_doc::edit::{AnnotOp, Rect, Style};

        let mut state = EditState::new(Path::new("/tmp/x.gif"), crate::edit::Media::Animated);
        assert!(!state.is_dirty(), "a fresh session is not dirty");
        state.push(AnnotOp::Rect {
            rect: Rect {
                x0: 4.0,
                y0: 4.0,
                x1: 30.0,
                y1: 20.0,
            },
            style: Style::default(),
            angle: 0.0,
        });
        // No grade and no crop: the annotation is the entire edit.
        assert!(state.doc.grade.is_identity());
        assert!(state.doc.crop.is_none());
        assert!(!state.doc.is_clean(), "annots alone must not read as clean");
        assert!(state.is_dirty(), "annots alone must make the session dirty");
        assert!(state.doc.summary().contains("annotation"));
        // …and it is the animated save that would run.
        assert_eq!(
            SaveRoute::of(Some(dlv_doc::DocKind::AnimatedStill)),
            Some(SaveRoute::Animated)
        );
    }

    /// `Esc` with the compare latched on puts the look back first, and only
    /// the next one closes the panel.
    #[test]
    fn escape_ends_a_latched_compare_before_it_closes_the_panel() {
        let launch = LaunchOptions {
            edit: false,
            info: false,
            autoplay: false,
            screenshot: None,
        };
        let mut app = App::new(None, Library::start(None, None), launch);
        app.window = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1280.0, 800.0));
        app.edit_mode = true;
        let mut state = EditState::new(Path::new("/tmp/x.png"), crate::edit::Media::Still);
        state.grade_open = true;
        app.edit = Some(state);
        assert!(app.grade_shown());
        app.grade_panel.press_compare(egui::Key::Backslash, 0.0);
        if let Some(state) = &app.edit {
            app.grade_panel.tick_compare(state, |_| false, 0.1);
        }
        assert_eq!(app.before(), Some(ui::gradepanel::Before::Latched));
        let input = gesture::Input {
            viewport: Vec2::new(1280.0, 800.0),
            touch: false,
            content: Vec2::new(4.0, 2.0),
            pointer: None,
            pointer_down: false,
            pointer_pressed: false,
            pointer_released: false,
            pointer_double: false,
            shift: false,
            secondary_pressed: false,
            secondary_down: false,
            secondary_released: false,
            middle_down: false,
            pointer_delta: Vec2::ZERO,
            velocity: Vec2::ZERO,
            ctrl: false,
            wheel: Vec::new(),
            zoom_delta: 1.0,
            now: Instant::now(),
        };
        app.escape(&input);
        assert_eq!(app.before(), None, "the compare is off");
        assert!(app.grade_shown(), "the panel is still up");
        app.escape(&input);
        assert!(
            !app.edit.as_ref().is_some_and(|s| s.grade_open),
            "now it closes"
        );
        assert!(app.edit_mode, "and edit mode stays");
    }
}
