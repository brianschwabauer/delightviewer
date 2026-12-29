//! The decode pipeline: the cold start of §4.1, extended in M1 into a small
//! library that can be asked for *any* file and that keeps the neighbors
//! warm, and in M2 into one that knows about time.
//!
//! Both cold-start workers still run before the window exists, so the
//! placeholder JPEG and the real decode are already in flight while wgpu is
//! picking an adapter. M1 added a request channel: sibling navigation asks for
//! the next file, and — the moment the current one lands — for the two files
//! on either side of it. M2 adds three things to that:
//!
//! - **Animated stills** decode here, to RGBA frames with delays (`animated.rs`).
//! - **Video and audio** do *not* decode here at all. The worker probes them
//!   and hands back a [`TemporalInfo`]; the pixels come from the dv-playback
//!   controller on the main thread, which owns the GPU.
//! - **Only stills are decoded on spec.** Warming a neighbor must never spin
//!   up a decoder, an audio device or a waveform pass for a file nobody is
//!   looking at — a folder of 4K video would have three decoders running to
//!   show one.
//!
//! What a non-still neighbor gets instead is [`warm_neighbor`]'s **cheap
//! pass** (2026-08-10), because "nothing" turned out to be too strict: the
//! keystroke onto a video was paying for a probe and the keystroke onto a PDF
//! for a page render, and both are things a warm lane can do without opening
//! anything that plays. A video's probe is cached as a [`Doc::Temporal`] exactly
//! as a navigation would have cached it, and a video's yazi thumbnail and a
//! PDF's first page are cached as **stand-ins** ([`ThumbCache`]) — small
//! pictures the app draws in the neighbor slot during a swipe and crossfades
//! out of when the real thing lands. The pass is made once per file per visit;
//! the `Deferred` that ends it is the record ([`warm_admits`]).
//!
//! The 2026-08-10 threading pass moved four more things off the threads that
//! could not afford them. **Decode is a pool of [`DECODE_WORKERS`] with two
//! lanes** ([`Queues`]), because one worker served in arrival order meant a
//! keystroke waiting behind a speculative warm. **The waveform** is its own
//! thread rather than the tail of a decode, because it is a whole second audio
//! pass and every later navigation used to queue behind it. **The premultiply
//! and the oversized-image downscale** happen here, so the frame that shows a
//! picture only hands the GPU a buffer ([`Msg::Ready`]). And **the directory
//! scan** is a worker too ([`Msg::Siblings`]): the window must not wait on a
//! 20 000-file `read_dir`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use dlv_doc::rawdev::RawImage;
use dlv_doc::vector::{self, VectorInfo};
use dlv_doc::{Animation, DocKind, Orientation, Still};
use dv_media::Waveform;

/// Pixels ready to become a texture.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub orientation: Orientation,
    pub kind: DocKind,
    /// The camera data behind a **developed** RAW, which edit mode grades
    /// from (`dlv_doc::rawdev`). `rgba` is then that data's neutral develop —
    /// the same size, the same orientation — so everything that only wants
    /// pixels (the texture, the clipboard, a thumbnail) reads it unchanged,
    /// and only the grade and the bake look here. `None` for every other
    /// still, a RAW shown by its camera preview included.
    pub raw: Option<Arc<RawImage>>,
    /// The color profile the file declared, when it is not sRGB
    /// (`dlv_doc::Still::profile`); `rgba` is already converted from it. For
    /// the details table.
    pub profile: Option<String>,
}

impl Frame {
    /// Display size, with the EXIF transform applied (§4.2 — to the *size*,
    /// never to the pixels).
    pub fn display_size(&self) -> (u32, u32) {
        self.orientation.apply_to_size(self.width, self.height)
    }

    /// What a grade or a bake of this still starts from: the camera data when
    /// there is some, else the pixels. A graded RAW baked from its neutral
    /// develop through the sRGB front end would be a different picture from
    /// the one on screen, so nothing that grades reads `rgba` directly.
    pub fn source(&self) -> dlv_doc::grade::Source<'_> {
        match &self.raw {
            Some(raw) => dlv_doc::grade::Source::Raw(raw),
            None => dlv_doc::grade::Source::Srgb(&self.rgba),
        }
    }
}

/// What the app needs to know about a video or audio file before handing it to
/// the playback controller (§4.6). The pixels and the clock come from
/// dv-playback; this is only the routing information.
///
/// Not `Copy` any more: the chapters ride along, shared rather than copied so
/// that the places that took an info by value still cost one refcount bump.
#[derive(Debug, Clone)]
pub struct TemporalInfo {
    pub kind: DocKind,
    pub duration_us: i64,
    pub has_video: bool,
    pub has_audio: bool,
    /// The decoded frame's size — what the player hands out, *before* the
    /// container's turn.
    pub width: u32,
    pub height: u32,
    /// The turn the container asks for (a phone's portrait clip carries a
    /// display matrix, not turned pixels), in the same words a still's EXIF
    /// tag is read in, so the texture path draws both the same way and never
    /// rotates a buffer.
    pub orientation: Orientation,
    /// The video frame rate as a rational — what M5's rawvideo export pipe
    /// has to be told, and the only place the source's timing is known.
    pub fps: (u32, u32),
    /// The container's chapters, in source order; empty for most files.
    pub chapters: Arc<[dv_media::Chapter]>,
    /// What the info bar calls this file — "H264 / AAC" — kept from the probe
    /// that opened it.
    ///
    /// A/V is the one thing no magic sniffer names, and `meta.rs` used to
    /// answer that by running `dv_media::probe` **again** on the info thread:
    /// a second ffmpeg open of a file this probe had already opened, for a
    /// string this probe already had. It rides here instead.
    pub codecs: Option<String>,
    /// The file has a sleeve: embedded artwork the audio view draws above the
    /// waveform (§4.6). Rides along from the probe for the same reason
    /// [`codecs`](Self::codecs) does — the alternative is opening the file a
    /// second time to ask a question the first open already answered — and it
    /// is what decides the audio view's *layout*, so the waveform can take its
    /// band immediately and nothing jumps when the picture arrives.
    pub has_cover_art: bool,
}

/// A decoded document, whatever kind it turned out to be.
#[derive(Clone)]
pub enum Doc {
    Still(Arc<Frame>),
    /// gif / apng / animated webp / avif sequence — loops, no transport (§1).
    Animated(Arc<Animation>),
    /// Video or audio: probed here, played by the controller.
    Temporal(TemporalInfo),
    /// A 3D model (§6 M11) or a sliced print (§6 M14): parsed on the decode
    /// worker into an indexed mesh or a list of extrusions, in millimeters,
    /// and drawn by `mesh.rs`. Shared rather than copied — the export renders
    /// from the same buffers the screen does.
    Model(Arc<dlv_doc::Scene>),
    /// PDF or SVG: opened on the vector worker, which keeps the document and
    /// answers page renders (§4.4). What crosses the channel is its *shape* —
    /// page count and page sizes — because pdfium's handles are not `Send`.
    Vector(Arc<VectorInfo>),
}

/// One finished page raster, on its way to a GPU texture (§4.4).
pub struct PageRaster {
    pub page: usize,
    /// The size that was *asked* for. `rerender.rs` compares against this, not
    /// against the size that came back, so a back end that rounds cannot make
    /// the app ask again forever.
    pub requested: (u32, u32),
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A job for the vector worker.
enum VecRequest {
    /// Open the document and render its first page at the default fit.
    Open { path: PathBuf, kind: DocKind },
    /// Rasterize one page at an exact size.
    Render {
        path: PathBuf,
        page: usize,
        width: u32,
        height: u32,
    },
    /// Read one page's text layer. The answer is [`Msg::Text`].
    Text { path: PathBuf, page: usize },
    /// Search the whole document for `query`, one page at a time between
    /// other requests. Replaces any search already running.
    Search {
        path: PathBuf,
        query: String,
        seq: u64,
    },
    /// Stop the search that is running, if any.
    StopSearch,
}

/// The passwords that opened protected PDFs this session, by path. Shared
/// with the workers that open files. Kept in memory only: never written,
/// logged or shown.
pub type Passwords = Arc<Mutex<HashMap<PathBuf, String>>>;

fn password_for(passwords: &Passwords, path: &Path) -> Option<String> {
    passwords
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .cloned()
}

/// Open the vector document at `path` with its remembered password, if any.
/// A password the open did not need is forgotten: the file was decrypted in
/// place, or replaced by one without a password.
fn open_vector(
    path: &Path,
    kind: DocKind,
    passwords: &Passwords,
) -> Result<Box<dyn dlv_doc::VectorDoc>, dlv_doc::DocError> {
    let password = password_for(passwords, path);
    let doc = vector::open(path, kind, password.as_deref())?;
    if password.is_some() && !doc.needs_password() {
        passwords
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
    }
    Ok(doc)
}

/// One page's worth of a search ([`Msg::Found`]).
pub struct Found {
    pub path: PathBuf,
    /// The search it answers ([`Library::search`]).
    pub seq: u64,
    pub page: usize,
    /// Each match on the page, as one box per line it covers, in page points.
    pub matches: Vec<Vec<dlv_doc::edit::Rect>>,
    /// Did the page have any text at all?
    pub has_text: bool,
}

/// The window the first page is rasterized against, before the app has told
/// anyone how big the window really is (§4.1 — no probe-then-size). Whatever it
/// gets wrong, the debounce corrects 220 ms later without a flash.
const DEFAULT_FIT: (f32, f32) = (875.0, 600.0);

/// Something the event loop must be woken for. The worker threads deliver on a
/// channel, not as winit events, so they ring this bell instead of the app
/// polling on a timer (M1's 2 ms `about_to_wait` bound).
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// What a worker sends back to the event loop.
pub enum Msg {
    /// T1: a **stand-in** for a file with no pixels on screen yet — yazi's
    /// cached preview, decoded, or a warmed PDF's first page. Orientation is
    /// already baked in by whoever wrote it, so this is always upright.
    ///
    /// Shared rather than owned: [`Library::poll`] keeps a copy in
    /// [`ThumbCache`] on the way past, so the same pixels serve the crossfade
    /// now and the neighbor slot on the next swipe.
    Placeholder(PathBuf, Arc<Frame>),
    /// T3: the real thing.
    Loaded(PathBuf, Doc),
    /// A still's **upload-ready** pixels: premultiplied, and already fitted to
    /// the device's texture limit. Sent just before the [`Msg::Loaded`] it
    /// belongs to, and swallowed by [`Library::poll`] — the app never sees this
    /// variant as a message, it takes the image out of
    /// [`Library::take_ready`] when it uploads.
    Ready(PathBuf, egui::ColorImage),
    /// An audio file's peaks, which take a full decode pass and so arrive
    /// after the file itself is already on screen (§4.6).
    Waveform(PathBuf, Arc<Waveform>),
    /// A song's sleeve, decoded to RGBA. Same shape as [`Waveform`](Msg::Waveform)
    /// and for the same reason: a picture nobody can show until it is decoded,
    /// decoded somewhere that is not the frame.
    Cover(PathBuf, Arc<dv_media::CoverArt>),
    /// A vector page, rasterized at the size the app asked for (§4.4).
    Page(PathBuf, PageRaster),
    /// The folder this file lives in, listed and sorted off the event loop.
    /// `path` is the file the scan was *asked about*, so the app can tell a
    /// listing for what is on screen from one for a folder it has since left.
    /// `given` is whether the order came with the list. `mark` is the count
    /// of the app's own changes to the list when the scan was asked for
    /// ([`Library::scan`]).
    Siblings {
        path: PathBuf,
        files: Vec<PathBuf>,
        given: bool,
        mark: u64,
    },
    /// A scan whose reader failed: nothing to adopt, and the scan is over.
    /// Swallowed by [`Library::poll`].
    Unlisted,
    /// A clipboard copy finished (`fileops::copy_async`). `quit` is the
    /// screenshot session's Enter: copy, then close the window.
    Clipboard {
        result: crate::fileops::OpResult,
        quit: bool,
    },
    /// `gio trash` finished. `Ok` carries the `trash:///…` URI the undo wants,
    /// which cannot be known until the file is actually in the trash — the
    /// toast went up before that (`App::trash` says why).
    Trashed(PathBuf, Result<Option<String>, String>),
    /// `gio trash --restore` finished, for the file it was asked about.
    Untrashed(PathBuf, Result<(), String>),
    /// Classified during a *preload*, given [`warm_neighbor`]'s cheap pass, and
    /// deliberately **not decoded**: temporal media and vector documents are too
    /// heavy to open speculatively.
    ///
    /// It is also the record that the pass has been made, which is what stops
    /// the next arrow key making it again ([`warm_admits`]).
    Deferred(PathBuf, DocKind),
    /// Terminal for this file: nothing more will arrive.
    Failed(PathBuf, String),
    /// A protected PDF that the stored password (if any) did not open.
    /// Terminal like [`Msg::Failed`], with its own variant so the app asks
    /// for a password instead of showing an error.
    Locked(PathBuf),
    /// One page's text layer ([`Library::text_layer`]).
    Text {
        path: PathBuf,
        page: usize,
        layer: Arc<dlv_doc::text::TextLayer>,
    },
    /// One page searched ([`Library::search`]).
    Found(Found),
    /// A search is over, for any reason: every page answered, its document
    /// could not be read, it failed, or it was replaced or stopped.
    SearchDone { path: PathBuf, seq: u64 },
    /// A RAW developed for edit mode ([`Library::develop`]): the still that
    /// replaces its camera preview, with its upload-ready pixels, or the
    /// sentence saying why it stays the preview.
    Developed(PathBuf, Result<Developed, String>),
}

/// A RAW's sensor data, developed: the still that replaces the camera's
/// preview in the library, and its texture's pixels, made on the same thread
/// for [`Msg::Ready`]'s reason.
pub struct Developed {
    pub frame: Arc<Frame>,
    pub ready: Option<egui::ColorImage>,
}

/// How many decoded neighbors to hold on to. Three is the current file plus
/// one on each side — exactly what the preload fills, so nothing is ever
/// evicted just to be fetched again by the next arrow key.
const CACHE_CAPACITY: usize = 3;

/// How many stand-ins to hold. Four: the file on screen and the two either
/// side, plus one spare so the entry for the file just *left* outlives the
/// keep-set recomputed the moment it stops being a neighbor.
///
/// They are small on purpose — a yazi thumbnail is a few hundred kilobytes and
/// a page warmed at [`DEFAULT_FIT`] is about two megabytes — which is the whole
/// reason a cache of them is affordable where a cache of decoders is not.
const THUMB_CAPACITY: usize = 4;

/// How many decode workers. Two, deliberately modest: the same machine is
/// running ffmpeg's decode threads, the vector worker and the bake's row bands,
/// and a third classifier would be taking cores off the playback this is meant
/// to leave room for. Two is what it takes for a *running* preload to stop
/// being able to hold up a keystroke.
const DECODE_WORKERS: usize = 2;

/// The texture limit a still is fitted to before the device has said what its
/// real one is — the first decode starts before wgpu has picked an adapter
/// (§4.1), so for a moment there is nobody to ask.
///
/// Every GPU wgpu will talk to on Linux allows at least this (it is wgpu's own
/// downlevel default), so an image that fits inside it needs no decision at
/// all. One that does not is left alone until the UI thread, which by the time
/// it draws knows the truth. See [`prepare_texture`].
const SAFE_MAX_SIDE: u32 = 8192;

/// How long the singleton warm-up waits before touching pdfium and resvg. The
/// cold-start budget §4.1 protects is 250 ms; this is comfortably past it, so
/// the warm-up cannot be the reason the first picture is late.
const WARM_DELAY: Duration = Duration::from_millis(500);

/// The decode queues: the file being *looked at*, and the neighbors being
/// warmed on spec.
///
/// Two deques rather than one channel, because a channel's only priority is
/// arrival order and arrival order is exactly wrong here. The neighbors of the
/// *previous* file are queued a whole keystroke before the next `→`, so a
/// single queue hands a worker a speculative warm while the file the user is
/// looking at waits behind it. A worker always drains `urgent` first.
///
/// A preload that is already *inside* a worker cannot be preempted — that is
/// what the second worker is for. A queued one can never be taken ahead of a
/// queued request, which is the guarantee that matters.
#[derive(Default)]
struct Queues {
    /// Files someone is looking at. Drained first, always.
    urgent: VecDeque<PathBuf>,
    /// Neighbors, warmed in case navigation lands on them.
    warm: VecDeque<PathBuf>,
    /// The library is gone; the workers may stop parking and exit.
    closed: bool,
}

/// The two lanes, the doorbell the workers park on, and the one fact the app
/// has to tell them.
#[derive(Default)]
struct Decode {
    queues: Mutex<Queues>,
    ready: Condvar,
    /// The device's maximum texture side, published by the app once there is a
    /// device to ask. 0 means "not yet" — see [`SAFE_MAX_SIDE`].
    max_side: AtomicU32,
}

impl Decode {
    fn push(&self, path: PathBuf, preload: bool) {
        let mut queues = self.lock();
        if preload {
            queues.warm.push_back(path);
        } else {
            queues.urgent.push_back(path);
        }
        drop(queues);
        self.ready.notify_one();
    }

    /// A warm neighbor someone has just navigated to: it changes lanes rather
    /// than waiting behind the rest of the warms. `true` when it was still
    /// queued — `false` means a worker already has it, and a running job cannot
    /// be preempted.
    fn promote(&self, path: &Path) -> bool {
        let mut queues = self.lock();
        let Some(i) = queues.warm.iter().position(|p| p == path) else {
            return false;
        };
        let path = queues.warm.remove(i).unwrap_or_else(|| path.to_path_buf());
        queues.urgent.push_back(path);
        true
    }

    /// The next job and whether it is speculative, parking until there is one.
    /// `None` means the library is gone and the worker should exit.
    fn take(&self) -> Option<(PathBuf, bool)> {
        let mut queues = self.lock();
        loop {
            if let Some(path) = queues.urgent.pop_front() {
                return Some((path, false));
            }
            if let Some(path) = queues.warm.pop_front() {
                return Some((path, true));
            }
            if queues.closed {
                return None;
            }
            queues = match self.ready.wait(queues) {
                Ok(g) => g,
                Err(e) => e.into_inner(),
            };
        }
    }

    fn close(&self) {
        self.lock().closed = true;
        self.ready.notify_all();
    }

    /// The published texture limit, or `None` while there is no device.
    fn max_side(&self) -> Option<u32> {
        match self.max_side.load(Ordering::Relaxed) {
            0 => None,
            n => Some(n),
        }
    }

    /// A poisoned queue is recovered rather than propagated: what it guards is
    /// two lists of paths, and refusing to decode anything for the rest of the
    /// session because one decode panicked would be the worse failure.
    fn lock(&self) -> std::sync::MutexGuard<'_, Queues> {
        self.queues.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The **stand-ins**, newest first: one small picture per path for a file whose
/// real pixels are not here yet.
///
/// Keyed by path *and* mtime, because the two things that fill it are both
/// derived from bytes on disk — yazi's thumbnail and a warmed page render — and
/// an overwrite (§6 M7) leaves both of them showing the file as it was. A key
/// that has moved is a miss, which costs one plain frame.
///
/// Eviction is by age past [`THUMB_CAPACITY`], and [`Library::prune`] retains
/// the same `{0, ±1}` keep-set the neighbor textures use, so in practice the
/// cap is a ceiling and not a policy.
#[derive(Default)]
struct ThumbCache {
    entries: VecDeque<(PathBuf, Option<SystemTime>, Arc<Frame>)>,
}

impl ThumbCache {
    fn put(&mut self, path: PathBuf, frame: Arc<Frame>) {
        let mtime = modified(&path);
        self.entries.retain(|(p, _, _)| *p != path);
        self.entries.push_front((path, mtime, frame));
        self.entries.truncate(THUMB_CAPACITY);
    }

    /// The stand-in for `path`, if it is still about the bytes on disk.
    fn get(&self, path: &Path) -> Option<&Arc<Frame>> {
        let (_, mtime, frame) = self.entries.iter().find(|(p, _, _)| p == path)?;
        (*mtime == modified(path)).then_some(frame)
    }

    fn retain(&mut self, keep: &[PathBuf]) {
        self.entries.retain(|(p, _, _)| keep.contains(p));
    }

    fn forget(&mut self, path: &Path) {
        self.entries.retain(|(p, _, _)| p != path);
    }
}

/// **The warm lane's admission rule**, as one answer that can be read in one
/// place — and asked without a worker pool draining the queue behind it.
///
/// - `warmed` — a pass has already been made for this path (`Library::deferred`,
///   which only a real request clears). Once is the whole budget: a folder of
///   video would otherwise re-probe both neighbors on every arrow key.
/// - `cached` — what the library already holds for it.
/// - `stand_in` — whether a stand-in for it is already held.
fn warm_admits(warmed: bool, cached: Option<&Doc>, stand_in: bool) -> bool {
    if warmed {
        return false;
    }
    match cached {
        // Nothing here yet: the ordinary warm — a still decodes in full,
        // anything else gets [`warm_neighbor`]'s cheap pass.
        None => true,
        // A **heavy** doc holds no pixels on this side at all, so a warm pass
        // still has a stand-in to fetch for it. That is what makes arrowing back
        // to the video or the PDF you just left as cheap as arrowing onto it the
        // first time — no second cache, no snapshot-on-close.
        Some(Doc::Temporal(_) | Doc::Vector(_)) => !stand_in,
        // The pixels are already here; there is nothing left to warm.
        Some(_) => false,
    }
}

/// A file's modification time, or `None` for anything unreadable — which
/// compares equal to itself, so a file that has gone away is not spuriously a
/// key change.
pub fn modified(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// What a file looks like from the outside: its modified time and length,
/// together. A `touch` that keeps the bytes is still a change by this measure,
/// and an editor that rewrites a file within one timestamp tick usually
/// changes its length.
pub type Stamp = (SystemTime, u64);

/// `path`'s [`Stamp`], or `None` for a file that is not there.
pub fn file_stamp(path: &Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The decode side of the app: two priority lanes out, results in, and a small
/// cache of what has already been decoded.
pub struct Library {
    decode: Arc<Decode>,
    /// The directory-scan worker's queue (§item 4).
    scans: Sender<Scan>,
    /// The channel the workers answer on, kept so the transient threads the app
    /// spawns for a trash or a clipboard copy can answer on it too.
    msgs: Sender<Msg>,
    /// The vector worker's queue. Separate from the decode worker's because a
    /// 4× page render must never sit behind a speculative still preload — and
    /// because pdfium has to stay on one thread for its whole life (`pdf.rs`).
    vectors: Sender<VecRequest>,
    rx: Receiver<Msg>,
    waker: Arc<OnceLock<Waker>>,
    cache: HashMap<PathBuf, Doc>,
    /// Upload-ready pixels for the stills in `cache`, until the frame that
    /// shows them takes them ([`Library::take_ready`]).
    ///
    /// One extra copy of a still, for as long as it has not reached the GPU.
    /// It is bounded by the same three-entry cache everything else here is, and
    /// what it buys is the ~20 ms premultiply of a 24 MP photograph off the
    /// frame that was supposed to draw it.
    ready: HashMap<PathBuf, egui::ColorImage>,
    /// Stand-ins for the files with no pixels here — see [`ThumbCache`].
    thumbs: ThumbCache,
    waveforms: HashMap<PathBuf, Arc<Waveform>>,
    /// Sleeves, on exactly the waveform's terms: same key, same eviction, same
    /// "arrives late and the view redraws when it does".
    covers: HashMap<PathBuf, Arc<dv_media::CoverArt>>,
    /// Requested and not yet answered — so a repeated navigation does not
    /// queue the same decode twice. Main-thread only, like the rest of this
    /// bookkeeping: the workers own no state but the queues, which is what
    /// keeps a pool as easy to reason about as the one worker was.
    in_flight: HashSet<PathBuf>,
    /// Warmed by a preload and not decoded — and, because that is the same
    /// thing, the record that a file's warm pass has been *spent*
    /// ([`warm_admits`]). Cleared by [`Library::request`]: looking at a file is
    /// what makes it worth warming again once it is left behind.
    deferred: HashMap<PathBuf, DocKind>,
    failed: HashMap<PathBuf, String>,
    /// Each file's [`Stamp`] when its decode was asked for. The open file is
    /// compared against this, so a neighbor that was rewritten after it was
    /// preloaded still counts as changed once it is on screen.
    stamps: HashMap<PathBuf, Option<Stamp>>,
    /// The newest scan sent: its folder, the folder's modified time and the
    /// app's change count when it was asked for.
    scanned: Option<(PathBuf, Option<SystemTime>, u64)>,
    /// A scan is on the worker. One at a time: an ask made meanwhile waits in
    /// `scan_next`, and a later ask replaces it.
    scanning: bool,
    scan_next: Option<(PathBuf, u64)>,
    /// The develop worker ([`Library::develop`]), started by the first
    /// develop.
    develops: OnceLock<Develops>,
    /// Passwords that opened protected PDFs ([`Passwords`]).
    passwords: Passwords,
    /// Protected PDFs that are waiting for a password.
    locked: HashSet<PathBuf>,
}

impl Library {
    /// Start the pipeline for `first` (§4.1): T1 on its own thread, T2/T3 on
    /// the worker that will go on serving every later request.
    ///
    /// `first` is `None` for a bare `delightviewer`, which has no file to race
    /// the window against. The workers still start here — the blank state's
    /// whole job is to be one keystroke away from a file, and paying for the
    /// threads at that keystroke instead would put them on the critical path
    /// of the one moment §4.1 exists to protect.
    ///
    /// `named` is the listing the command line gave, when it named several
    /// paths: the order the arrows walk, ahead of delightfile's.
    pub fn start(first: Option<&Path>, named: Option<Vec<PathBuf>>) -> Library {
        Library::launch(first, named, true).0
    }

    /// A library whose scans are not answered: the test reads them off the
    /// channel and answers by hand.
    #[cfg(test)]
    pub fn start_unscanned(first: &Path) -> (Library, Receiver<Scan>) {
        let (lib, scans) = Library::launch(Some(first), None, false);
        (lib, scans.expect("the scan channel"))
    }

    fn launch(
        first: Option<&Path>,
        named: Option<Vec<PathBuf>>,
        scanner: bool,
    ) -> (Library, Option<Receiver<Scan>>) {
        let (msg_tx, rx) = mpsc::channel();
        let (vectors, vec_rx) = mpsc::channel::<VecRequest>();
        let (scans, scan_rx) = mpsc::channel::<Scan>();
        let waker: Arc<OnceLock<Waker>> = Arc::new(OnceLock::new());
        let decode = Arc::new(Decode::default());
        let passwords: Passwords = Arc::default();

        if let Some(first) = first {
            spawn_placeholder(first.to_path_buf(), msg_tx.clone(), waker.clone());
        }
        spawn_vector_worker(vec_rx, msg_tx.clone(), waker.clone(), passwords.clone());
        let scan_rx = match scanner {
            true => {
                spawn_scan_worker(scan_rx, msg_tx.clone(), waker.clone());
                None
            }
            false => Some(scan_rx),
        };
        for _ in 0..DECODE_WORKERS {
            spawn_worker(
                decode.clone(),
                msg_tx.clone(),
                vectors.clone(),
                waker.clone(),
                passwords.clone(),
            );
        }
        spawn_warmup();

        let mut lib = Library {
            decode,
            scans,
            msgs: msg_tx,
            vectors,
            rx,
            waker,
            cache: HashMap::new(),
            ready: HashMap::new(),
            thumbs: ThumbCache::default(),
            waveforms: HashMap::new(),
            covers: HashMap::new(),
            in_flight: HashSet::new(),
            deferred: HashMap::new(),
            failed: HashMap::new(),
            stamps: HashMap::new(),
            scanned: None,
            scanning: false,
            scan_next: None,
            develops: OnceLock::new(),
            passwords,
            locked: HashSet::new(),
        };
        if let Some(first) = first {
            lib.request(first);
            let rows = launch_rows(named, std::env::var_os(dlv_doc::siblings::ROWS_ENV));
            // The app starts on a one-file list nobody has changed yet.
            lib.send_scan(first, rows, 0);
        }
        (lib, scan_rx)
    }

    /// Send a scan, remembering the folder's modified time now, before the
    /// listing is read, so a change made during the scan is still seen.
    fn send_scan(&mut self, path: &Path, rows: Option<Rows>, mark: u64) {
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let stamp = modified(&dir);
        self.scanned = Some((dir, stamp, mark));
        self.scanning = true;
        let _ = self.scans.send((path.to_path_buf(), rows, mark));
    }

    /// Does the newest scan asked for cover `path`'s folder as it is now,
    /// and the list as the app has changed it (`mark`)? A scan waiting for
    /// the running one does: it reads the folder when it goes.
    pub fn listing_current(&self, path: &Path, mark: u64) -> bool {
        let dir = path.parent().unwrap_or(Path::new("."));
        let waiting = self
            .scan_next
            .as_ref()
            .is_some_and(|(p, m)| p.parent() == Some(dir) && *m == mark);
        waiting
            || self
                .scanned
                .as_ref()
                .is_some_and(|(d, at, m)| d == dir && *at == modified(dir) && *m == mark)
    }

    /// The newest scan sent: its folder and that folder's modified time then.
    #[cfg(test)]
    pub fn scanned(&self) -> Option<(&Path, Option<SystemTime>)> {
        self.scanned
            .as_ref()
            .map(|(dir, at, _)| (dir.as_path(), *at))
    }

    /// The stamp `path` had when its decode was asked for. `None` when it was
    /// never asked for, or has been forgotten since.
    pub fn baseline(&self, path: &Path) -> Option<Option<Stamp>> {
        self.stamps.get(path).copied()
    }

    /// Is a decode of `path` queued or running?
    pub fn in_flight(&self, path: &Path) -> bool {
        self.in_flight.contains(path)
    }

    /// Hand the workers the event loop's doorbell. Set once, after the event
    /// loop exists — the workers start before it does (§4.1).
    pub fn set_waker(&self, waker: Waker) {
        let _ = self.waker.set(waker);
    }

    /// The same doorbell, for a worker the library does not own — M4's save
    /// worker (`export.rs`), which is built lazily on the first save and so
    /// cannot be handed the proxy at startup.
    pub fn waker_handle(&self) -> Arc<OnceLock<Waker>> {
        self.waker.clone()
    }

    /// The channel the workers answer on, for the transient threads the app
    /// runs a trash or a clipboard copy on (`fileops`). They are the app's
    /// threads, not the library's, but there is one doorbell and one inbox and
    /// they belong here.
    pub fn sender(&self) -> Sender<Msg> {
        self.msgs.clone()
    }

    /// Tell the workers how large a texture this device can hold, so the
    /// downscale of an oversized image happens there rather than inside a frame
    /// (§item 3). Called every frame; it is one relaxed store of a number that
    /// never changes after the first.
    pub fn set_max_texture_side(&self, max: u32) {
        if max > 0 && self.decode.max_side.load(Ordering::Relaxed) != max {
            self.decode.max_side.store(max, Ordering::Relaxed);
        }
    }

    /// List `path`'s folder on the scan worker. The answer is
    /// [`Msg::Siblings`], tagged with this same path and `mark`, the app's
    /// count of its own changes to the list. With a scan already running this
    /// one waits for it, replacing any ask that was already waiting.
    pub fn scan(&mut self, path: &Path, mark: u64) {
        if self.scanning {
            self.scan_next = Some((path.to_path_buf(), mark));
            return;
        }
        self.send_scan(path, None, mark);
    }

    /// Is a scan on the worker?
    pub fn scanning(&self) -> bool {
        self.scanning
    }

    /// A scan has ended: the ask that waited for it goes now.
    fn scan_landed(&mut self) {
        self.scanning = false;
        if let Some((path, mark)) = self.scan_next.take() {
            self.send_scan(&path, None, mark);
        }
    }

    /// The upload-ready pixels for `path`, if a worker made some. Taken, not
    /// borrowed: the next thing that happens to them is `load_texture`, and
    /// holding a second copy after that would be holding it for nothing.
    pub fn take_ready(&mut self, path: &Path) -> Option<egui::ColorImage> {
        self.ready.remove(path)
    }

    /// Ask for `path` unless it is already decoded, already queued, or already
    /// known to be undecodable. A file that a *preload* deferred is asked for
    /// again here: this call means someone is looking at it.
    pub fn request(&mut self, path: &Path) {
        self.deferred.remove(path);
        if self.cache.contains_key(path) || self.failed.contains_key(path) {
            return;
        }
        self.enqueue(path, false);
    }

    /// Warm `path` in case navigation lands on it.
    ///
    /// A still is decoded in full. Everything else gets [`warm_neighbor`]'s
    /// cheap pass instead — and gets it **once**: `deferred` doubles as the
    /// record that the pass has been made, and only a real [`Library::request`]
    /// clears it. Without that a folder of video would re-probe both
    /// neighbors on every arrow key.
    pub fn preload(&mut self, path: &Path) {
        let admit = warm_admits(
            self.deferred.contains_key(path),
            self.cache.get(path),
            self.thumbs.get(path).is_some(),
        );
        if !admit || self.failed.contains_key(path) {
            return;
        }
        self.enqueue(path, true);
    }

    /// The stand-in for `path` — a yazi thumbnail or a warmed first page —
    /// while its real pixels are elsewhere or nowhere.
    pub fn thumb(&self, path: &Path) -> Option<Arc<Frame>> {
        self.thumbs.get(path).cloned()
    }

    /// Put `path` in a lane, unless a worker already has it.
    fn enqueue(&mut self, path: &Path, preload: bool) {
        if self.in_flight.contains(path) {
            // Already queued, or already inside a worker. If it is queued as a
            // *warm* and this is the real ask, it changes lanes — which is also
            // what stops a navigation onto a just-preloaded video from being
            // answered with the `Deferred` the preload policy would have sent.
            if !preload {
                self.decode.promote(path);
            }
            return;
        }
        self.in_flight.insert(path.to_path_buf());
        // Taken before the worker reads the file: a change made while it
        // decodes then shows up as a change, never as the baseline.
        self.stamps.insert(path.to_path_buf(), file_stamp(path));
        self.decode.push(path.to_path_buf(), preload);
    }

    /// Ask the vector worker for one page at an exact pixel size (§4.4). The
    /// answer arrives as [`Msg::Page`].
    pub fn render_page(&self, path: &Path, page: usize, width: u32, height: u32) {
        let _ = self.vectors.send(VecRequest::Render {
            path: path.to_path_buf(),
            page,
            width,
            height,
        });
    }

    /// Ask the vector worker for one page's text layer. The answer arrives
    /// as [`Msg::Text`].
    pub fn text_layer(&self, path: &Path, page: usize) {
        let _ = self.vectors.send(VecRequest::Text {
            path: path.to_path_buf(),
            page,
        });
    }

    /// Search the document at `path` for `query`, page by page. Each page
    /// answers as [`Msg::Found`] tagged with `seq`; a new search replaces the
    /// one running.
    pub fn search(&self, path: &Path, query: &str, seq: u64) {
        let _ = self.vectors.send(VecRequest::Search {
            path: path.to_path_buf(),
            query: query.to_string(),
            seq,
        });
    }

    /// Stop the running search.
    pub fn stop_search(&self) {
        let _ = self.vectors.send(VecRequest::StopSearch);
    }

    /// Try `password` on the protected PDF at `path`: it is remembered for
    /// the session and the file is opened again. A wrong one comes back as
    /// [`Msg::Locked`], which forgets it.
    pub fn unlock(&mut self, path: &Path, password: String) {
        self.passwords
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(path.to_path_buf(), password);
        self.forget(path);
        self.request(path);
    }

    /// Is `path` a protected PDF waiting for its password?
    pub fn is_locked(&self, path: &Path) -> bool {
        self.locked.contains(path)
    }

    /// Drop what a canceled password try opened: the file is locked again
    /// and its password forgotten, as if the try had not been made.
    pub fn relock(&mut self, path: &Path) {
        self.forget_password(path);
        self.forget(path);
        self.locked.insert(path.to_path_buf());
        self.failed
            .insert(path.to_path_buf(), dlv_doc::DocError::Password.to_string());
    }

    /// Drop the password remembered for `path`: one that was tried and never
    /// confirmed by an open.
    pub fn forget_password(&mut self, path: &Path) {
        self.passwords
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(path);
    }

    /// The password that opened `path`, for the print path's own open.
    pub fn password(&self, path: &Path) -> Option<String> {
        password_for(&self.passwords, path)
    }

    /// Develop the RAW at `path` for edit mode. The answer is
    /// [`Msg::Developed`].
    ///
    /// Not one of the decode workers: those are what keep a keystroke from
    /// waiting behind a preload, and a third of a second of demosaic in one of
    /// them is exactly the wait they exist to prevent. It has a worker of its
    /// own instead, **one**, behind a one-place mailbox ([`Develops`]): a
    /// develop asked for while another is waiting replaces it, the one that
    /// is running stops at its next stage once it has been superseded, and so
    /// a swipe across ten RAWs in edit mode is at most one develop running
    /// and one waiting — about 220 MB each — rather than ten at once. Nor
    /// does the answer go into the cache by itself — the app decides whether
    /// it still wants it ([`Library::adopt_developed`]), because by the time
    /// it lands the viewer may be on another file.
    pub fn develop(&self, path: &Path) {
        self.develops
            .get_or_init(|| {
                spawn_developer(self.decode.clone(), self.msgs.clone(), self.waker.clone())
            })
            .request(path);
    }

    /// The develop asked for last is not wanted any more: it stops at its
    /// next stage, or never starts, and answers nothing.
    pub fn cancel_develop(&self) {
        if let Some(develops) = self.develops.get() {
            develops.cancel();
        }
    }

    /// Put a developed RAW in the place of the still decoded for `path`, for
    /// as long as the cache keeps the entry. Only over a still: a path the
    /// cache has since let go of, or that is now something else, is left as
    /// it is.
    pub fn adopt_developed(&mut self, path: &Path, frame: Arc<Frame>) -> bool {
        match self.cache.get_mut(path) {
            Some(Doc::Still(f)) => {
                *f = frame;
                self.ready.remove(path);
                true
            }
            _ => false,
        }
    }

    /// Forget everything known about `path` — after a rename or an edit, the
    /// bytes behind that name are not what we decoded.
    pub fn forget(&mut self, path: &Path) {
        self.cache.remove(path);
        self.ready.remove(path);
        self.thumbs.forget(path);
        self.waveforms.remove(path);
        self.covers.remove(path);
        self.failed.remove(path);
        self.deferred.remove(path);
        self.in_flight.remove(path);
        self.stamps.remove(path);
        self.locked.remove(path);
    }

    pub fn get(&self, path: &Path) -> Option<&Doc> {
        self.cache.get(path)
    }

    /// The decoded pixels of a *still*, which is the only kind the clipboard
    /// and the save path can work with.
    pub fn still(&self, path: &Path) -> Option<&Arc<Frame>> {
        match self.cache.get(path) {
            Some(Doc::Still(f)) => Some(f),
            _ => None,
        }
    }

    /// The decoded animation for `path`, when one is loaded (§6 M6: the save
    /// worker bakes from these frames, shared rather than copied).
    pub fn animation(&self, path: &Path) -> Option<&Arc<dlv_doc::Animation>> {
        match self.cache.get(path) {
            Some(Doc::Animated(a)) => Some(a),
            _ => None,
        }
    }

    pub fn waveform(&self, path: &Path) -> Option<&Arc<Waveform>> {
        self.waveforms.get(path)
    }

    /// The decoded sleeve for `path`, once its thread has answered.
    pub fn cover(&self, path: &Path) -> Option<&Arc<dv_media::CoverArt>> {
        self.covers.get(path)
    }

    pub fn error(&self, path: &Path) -> Option<&str> {
        self.failed.get(path).map(|s| s.as_str())
    }

    /// Drain the worker channel into the cache, handing back the messages the
    /// app treats specially and whether anything arrived at all.
    pub fn poll(&mut self) -> (Vec<Msg>, bool) {
        let mut out = Vec::new();
        let mut got = false;
        while let Ok(msg) = self.rx.try_recv() {
            got = true;
            match msg {
                Msg::Loaded(path, doc) => {
                    self.in_flight.remove(&path);
                    self.cache.insert(path.clone(), doc.clone());
                    out.push(Msg::Loaded(path, doc));
                }
                // Not a message the app handles — it is the *pixels* for the
                // `Loaded` right behind it, parked where the upload will find
                // them.
                Msg::Ready(path, image) => {
                    self.ready.insert(path, image);
                }
                Msg::Waveform(path, w) => {
                    self.waveforms.insert(path.clone(), w.clone());
                    out.push(Msg::Waveform(path, w));
                }
                // Filed, then forwarded: the redraw reads the pixels back out
                // of here, but the app still wants the message — it is what
                // starts the fade.
                Msg::Cover(path, c) => {
                    self.covers.insert(path.clone(), c.clone());
                    out.push(Msg::Cover(path, c));
                }
                // The scan is over, so the ask that waited for it goes. The
                // answer is the app's to adopt or drop (`Msg::Siblings`).
                Msg::Siblings { .. } => {
                    self.scan_landed();
                    out.push(msg);
                }
                Msg::Unlisted => self.scan_landed(),
                // Rasters are GPU-bound and large; they go straight through to
                // the app, which owns the page-texture cache (§4.4).
                Msg::Page(path, raster) => out.push(Msg::Page(path, raster)),
                Msg::Deferred(path, kind) => {
                    self.in_flight.remove(&path);
                    self.deferred.insert(path.clone(), kind);
                    out.push(Msg::Deferred(path, kind));
                }
                Msg::Failed(path, e) => {
                    self.in_flight.remove(&path);
                    self.locked.remove(&path);
                    // The error view shows this, and a stream's error can
                    // carry its URL with the password in it.
                    let e = dlv_doc::without_userinfo(&e).into_owned();
                    self.failed.insert(path.clone(), e.clone());
                    out.push(Msg::Failed(path, e));
                }
                // A password that did not open it is not kept.
                Msg::Locked(path) => {
                    self.in_flight.remove(&path);
                    self.passwords
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&path);
                    self.locked.insert(path.clone());
                    self.failed
                        .insert(path.clone(), dlv_doc::DocError::Password.to_string());
                    out.push(Msg::Locked(path));
                }
                // Filed on the way past: the app wants it *now* if it is the
                // file on screen, and the neighbor slot wants it later either
                // way.
                Msg::Placeholder(path, frame) => {
                    self.thumbs.put(path.clone(), frame.clone());
                    out.push(Msg::Placeholder(path, frame));
                }
                other => out.push(other),
            }
        }
        (out, got)
    }

    /// Evict everything that is not `keep`, oldest-irrelevant first. The cache
    /// is three entries; this is a retain, not an LRU.
    pub fn prune(&mut self, keep: &[PathBuf]) {
        self.waveforms.retain(|p, _| keep.contains(p));
        self.covers.retain(|p, _| keep.contains(p));
        // The warm artifacts follow the same keep-set as the textures made from
        // them: a stand-in for a file two away is a picture nothing can reveal.
        self.thumbs.retain(keep);
        if self.cache.len() > CACHE_CAPACITY {
            self.cache.retain(|p, _| keep.contains(p));
            // The ready copies follow the cache exactly — a still nobody is
            // going to draw has no texture to be made ready for.
            self.ready.retain(|p, _| keep.contains(p));
        }
        // A stamp lives as long as anything it is the baseline for.
        let (cache, failed, in_flight, deferred) =
            (&self.cache, &self.failed, &self.in_flight, &self.deferred);
        self.stamps.retain(|p, _| {
            cache.contains_key(p)
                || failed.contains_key(p)
                || in_flight.contains(p)
                || deferred.contains_key(p)
        });
    }
}

impl Drop for Library {
    /// The workers park on a condvar rather than on a channel now, so closing
    /// the library has to say so out loud — a `Sender` going away used to be
    /// the whole message.
    fn drop(&mut self) {
        self.decode.close();
    }
}

// ── The develop worker ─────────────────────────────────────────────────────

/// The develop worker's inbox: the one develop waiting to start, and the
/// number of the newest one asked for.
struct DevelopInbox {
    waiting: Mutex<crate::ui::histogram::Latest<(u64, PathBuf)>>,
    ready: Condvar,
    /// Every request, and every cancel, takes the next number. A develop
    /// whose number is no longer this one has been superseded.
    newest: AtomicU64,
}

/// One long-lived develop worker and the latest-wins mailbox in front of it
/// — the histogram's pattern (`ui::histogram`), plus a cancel: the develop
/// that is running asks between its stages whether it is still the newest,
/// and stops when it is not. At most one develop ever runs.
pub struct Develops {
    inbox: Arc<DevelopInbox>,
}

impl Develops {
    /// Start the worker. `run` develops one file, asking the function it is
    /// handed between stages whether it has been superseded, and gives
    /// `None` when it stopped because it had; `send` takes an answer to
    /// whoever asked. A develop superseded by the time it finishes sends
    /// nothing either: nobody is waiting for it.
    pub fn spawn<T: Send + 'static>(
        run: impl Fn(&Path, &dyn Fn() -> bool) -> Option<T> + Send + 'static,
        send: impl Fn(PathBuf, T) + Send + 'static,
    ) -> Develops {
        let inbox = Arc::new(DevelopInbox {
            waiting: Mutex::new(crate::ui::histogram::Latest::default()),
            ready: Condvar::new(),
            newest: AtomicU64::new(0),
        });
        let worker = inbox.clone();
        std::thread::spawn(move || loop {
            let (seq, path) = {
                let mut slot = worker.waiting.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(job) = slot.take() {
                        break job;
                    }
                    slot = worker.ready.wait(slot).unwrap_or_else(|e| e.into_inner());
                }
            };
            let superseded = || worker.newest.load(Ordering::Acquire) != seq;
            if superseded() {
                continue;
            }
            if let Some(answer) = run(&path, &superseded) {
                if !superseded() {
                    send(path, answer);
                }
            }
        });
        Develops { inbox }
    }

    /// Develop `path`, in place of whatever was waiting and ahead of
    /// whatever is running, which stops.
    pub fn request(&self, path: &Path) {
        let mut slot = self.inbox.waiting.lock().unwrap_or_else(|e| e.into_inner());
        let seq = self.inbox.newest.fetch_add(1, Ordering::AcqRel) + 1;
        slot.put((seq, path.to_path_buf()));
        drop(slot);
        self.inbox.ready.notify_one();
    }

    /// Nothing is wanted: the waiting develop goes, the running one stops.
    pub fn cancel(&self) {
        let mut slot = self.inbox.waiting.lock().unwrap_or_else(|e| e.into_inner());
        self.inbox.newest.fetch_add(1, Ordering::AcqRel);
        slot.take();
    }
}

/// The app's develop worker: a CR2 decoded and demosaiced
/// (`rawdev::decode_cancellable`, which asks after the read, the lossless
/// decode and the demosaic), its neutral develop, asked again after that,
/// and the texture's pixels.
fn spawn_developer(decode: Arc<Decode>, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>) -> Develops {
    Develops::spawn(
        move |path: &Path, superseded: &dyn Fn() -> bool| {
            let t = Instant::now();
            // A panic in here would leave the app waiting on an answer that
            // never comes, so it is caught and reported as a failure like any
            // other: the camera's preview stays, and edit mode still opens.
            let developed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let raw = match dlv_doc::rawdev::decode_cancellable(path, superseded) {
                    Ok(raw) => raw,
                    Err(dlv_doc::DocError::Canceled) => return None,
                    Err(e) => return Some(Err(e.to_string())),
                };
                let rgba = dlv_doc::rawdev::develop_neutral(&raw);
                if superseded() {
                    return None;
                }
                let frame = Frame {
                    width: raw.width,
                    height: raw.height,
                    rgba,
                    orientation: raw.orientation,
                    kind: DocKind::Still,
                    raw: Some(Arc::new(raw)),
                    profile: None,
                };
                let ready = prepare_texture(&frame, decode.max_side());
                Some(Ok(Developed {
                    frame: Arc::new(frame),
                    ready,
                }))
            }))
            .unwrap_or_else(|_| Some(Err("the RAW could not be developed".to_string())));
            match &developed {
                Some(Ok(d)) => log::info!(
                    "developed {}x{} in {:.0}ms  {}",
                    d.frame.width,
                    d.frame.height,
                    t.elapsed().as_secs_f32() * 1e3,
                    path.display()
                ),
                Some(Err(e)) => log::info!("not developed: {e}"),
                None => log::debug!("develop of {} superseded", path.display()),
            }
            developed
        },
        move |path, result| {
            let _ = tx.send(Msg::Developed(path, result));
            wake(&waker);
        },
    )
}

/// Ring the event loop's doorbell, if it has been hung yet.
pub(crate) fn wake(waker: &Arc<OnceLock<Waker>>) {
    if let Some(w) = waker.get() {
        w();
    }
}

/// What a file whose parser panicked shows in place of its picture.
pub(crate) const CRASHED: &str = "the decoder crashed on this file";

/// Run `work` on `path`, turning a panic into `Err(CRASHED)` and an error in
/// the log, so the worker that called it lives on to serve the next file.
///
/// Every worker that parses file content goes through this: each file it
/// opens is untrusted, and a panic would otherwise end the thread and every
/// request queued behind it.
pub(crate) fn contain<T>(path: &Path, work: impl FnOnce() -> T) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).map_err(|payload| {
        let why = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("a panic with no message");
        log::error!("{CRASHED}: {}: {why}", path.display());
        CRASHED.to_string()
    })
}

/// **T1** — yazi's preview cache. Strictly best-effort (§4.1): a miss, a
/// stale entry, a different yazi, all just mean no placeholder.
fn spawn_placeholder(path: PathBuf, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>) {
    std::thread::spawn(move || {
        let t = Instant::now();
        let Some(frame) = contain(&path, || yazi_thumb(&path)).ok().flatten() else {
            log::debug!("yazi placeholder: miss ({:?})", t.elapsed());
            return;
        };
        log::info!(
            "t+{:>6.1}ms  placeholder-decoded  {}x{}",
            crate::since_start_ms(),
            frame.width,
            frame.height
        );
        let _ = tx.send(Msg::Placeholder(path, Arc::new(frame)));
        wake(&waker);
    });
}

/// yazi's cached preview for `path`, decoded. `None` for every kind of miss —
/// no cache dir, no entry, an entry that is not an image.
///
/// **yazi previews more than pictures**, which is the whole reason this is
/// reachable from the warm lane now: the same cache directory holds the frame it
/// grabbed from a video and the page it rendered from a PDF, under a key that
/// already includes the file's mtime. Finding one costs a hash and a small JPEG
/// decode.
fn yazi_thumb(path: &Path) -> Option<Frame> {
    let bytes = dlv_doc::yazi_cache::lookup(path)?;
    let img = match image::load_from_memory(&bytes) {
        Ok(img) => img,
        Err(_) => {
            log::debug!("yazi placeholder: cached file is not an image");
            return None;
        }
    };
    let rgba = img.to_rgba8();
    Some(Frame {
        width: rgba.width(),
        height: rgba.height(),
        rgba: rgba.into_raw(),
        orientation: Orientation::Normal,
        kind: DocKind::Still,
        raw: None,
        profile: None,
    })
}

/// **The warm lane's stand-in pass** — what a neighbor that is not a still is
/// worth doing speculatively.
///
/// The preload policy's rule has not changed: no decoder, no player, no audio
/// device, no waveform for a file nobody is looking at. But "nothing" was too
/// strict, because two things about a video and a PDF are cheap and both of them
/// are exactly what the keystroke pays for:
///
/// - **a video's probe**, cached as a [`Doc::Temporal`] just as a navigation
///   would have cached it, so landing on the clip opens the player without an
///   ffmpeg open in front of it — and so `doc_size` can answer its aspect for
///   the ghost slab before anything has decoded;
/// - **a PDF's first page** at [`DEFAULT_FIT`], which pdfium can be asked for
///   from this thread because every entry into the library in `dlv_doc::vector`
///   takes one process-global lock and the document never leaves the function.
///   The vector worker's one-document model is untouched: nothing here is handed
///   to it, and nothing it holds is read.
///
/// Plus yazi's thumbnail, which is the only picture available for a video
/// without opening a decoder.
///
/// Every one of these is best-effort and silent on failure: a warm that comes
/// back with nothing costs the keystroke exactly what it costs today.
fn warm_neighbor(
    path: &Path,
    kind: DocKind,
    tx: &Sender<Msg>,
    waker: &Arc<OnceLock<Waker>>,
    passwords: &Passwords,
) {
    match kind {
        DocKind::Video => {
            if let Some(frame) = yazi_thumb(path) {
                if tx
                    .send(Msg::Placeholder(path.to_path_buf(), Arc::new(frame)))
                    .is_err()
                {
                    return;
                }
                wake(waker);
            }
            match probe_temporal(path, kind) {
                Ok(info) => {
                    log::debug!(
                        "warmed probe {}x{} {:?} {:.1}s  {}",
                        info.width,
                        info.height,
                        info.orientation,
                        info.duration_us as f32 / 1e6,
                        path.display()
                    );
                    let _ = tx.send(Msg::Loaded(path.to_path_buf(), Doc::Temporal(info)));
                    wake(waker);
                }
                Err(e) => log::debug!("warm probe {}: {e}", path.display()),
            }
        }
        // **SVG is left out on purpose.** resvg opens and draws an icon in
        // single milliseconds, so there is nothing here to buy — and its raster
        // carries its own alpha (§6 M12), which the stand-in's upload path
        // (`from_rgba_unmultiplied`) would multiply a second time. A font's
        // specimen sheet is composed rather than read, and is just as fast.
        DocKind::Pdf => {
            let password = password_for(passwords, path);
            if let Some(frame) = warm_first_page(path, kind, password.as_deref()) {
                let _ = tx.send(Msg::Placeholder(path.to_path_buf(), Arc::new(frame)));
                wake(waker);
            }
        }
        _ => {}
    }
}

/// Page 1 of a vector document at the default fit, opened and closed inside
/// this call. Opaque by construction — pdfium composites a page onto white — so
/// premultiplied and unmultiplied are the same bytes and it can go down the
/// stand-in path as-is.
fn warm_first_page(path: &Path, kind: DocKind, password: Option<&str>) -> Option<Frame> {
    let t = Instant::now();
    let doc = vector::open(path, kind, password).ok()?;
    let (w, h) = vector::raster_size(doc.page_size(0)?, DEFAULT_FIT, 1);
    let page = doc.render(0, w, h).ok()?;
    log::debug!(
        "warmed page 1 at {}x{} in {:.1}ms  {}",
        page.width,
        page.height,
        t.elapsed().as_secs_f32() * 1e3,
        path.display()
    );
    Some(Frame {
        width: page.width,
        height: page.height,
        rgba: page.rgba,
        orientation: Orientation::Normal,
        kind,
        raw: None,
        profile: None,
    })
}

/// **T2 + T3** — classify, then decode, for every file the app asks about.
/// They share a thread: classification reads the first 64 KiB the decoder is
/// about to read anyway, so splitting them would buy a page-cache hit and cost
/// a thread.
///
/// [`DECODE_WORKERS`] of them, taking from [`Queues`] — the file on screen
/// first, the speculative warms after. The reasoning that used to live here
/// ("the app requests before it preloads, so a queue is already a priority
/// queue") was true of the *order things are asked in* and false of the order
/// they come out: the neighbors of file N are queued before the request for
/// file N+1 exists.
fn spawn_worker(
    decode: Arc<Decode>,
    tx: Sender<Msg>,
    vectors: Sender<VecRequest>,
    waker: Arc<OnceLock<Waker>>,
    passwords: Passwords,
) {
    std::thread::spawn(move || {
        while let Some((path, preload)) = decode.take() {
            // A panic in a parser is this file's failure, not the worker's.
            match contain(&path, || {
                serve_file(&path, preload, &decode, &tx, &vectors, &waker, &passwords)
            }) {
                Ok(true) => {}
                Ok(false) => return, // the app is gone
                Err(e) => {
                    if tx.send(Msg::Failed(path, e)).is_err() {
                        return;
                    }
                    wake(&waker);
                }
            }
        }
    });
}

/// Classify and decode one file for [`spawn_worker`]. `false` means the app
/// is gone and the worker should stop.
fn serve_file(
    path: &Path,
    preload: bool,
    decode: &Decode,
    tx: &Sender<Msg>,
    vectors: &Sender<VecRequest>,
    waker: &Arc<OnceLock<Waker>>,
    passwords: &Passwords,
) -> bool {
    let path = path.to_path_buf();
    let kind = match dlv_doc::classify(&path) {
        Ok(k) => k,
        Err(e) => {
            let _ = tx.send(Msg::Failed(path, e.to_string()));
            wake(waker);
            return true;
        }
    };
    log::info!("t+{:>6.1}ms  classified  {kind:?}", crate::since_start_ms());

    // Preload policy (§6 M2): only stills are *decoded* speculatively.
    // Everything else gets the cheap pass and then says so — the
    // `Deferred` is what stops the next arrow key warming it again.
    if preload && !matches!(kind, DocKind::Still) {
        warm_neighbor(&path, kind, tx, waker, passwords);
        let _ = tx.send(Msg::Deferred(path, kind));
        wake(waker);
        return true;
    }

    let msg = match kind {
        DocKind::Still => match dlv_doc::decode_still(&path) {
            Ok(still) => {
                log::info!(
                    "t+{:>6.1}ms  decoded  {}x{} {:?}  {}",
                    crate::since_start_ms(),
                    still.width,
                    still.height,
                    still.orientation,
                    path.display()
                );
                let frame = from_still(still, kind);
                // The premultiply and the oversized-image shrink, here
                // rather than in the frame that draws it (§item 3). It
                // goes out *before* the `Loaded` it belongs to, so the
                // pixels are already parked when the app is told there
                // is a picture.
                if let Some(image) = prepare_texture(&frame, decode.max_side()) {
                    if tx.send(Msg::Ready(path.clone(), image)).is_err() {
                        return false;
                    }
                }
                Msg::Loaded(path.clone(), Doc::Still(Arc::new(frame)))
            }
            Err(e) => Msg::Failed(path.clone(), e.to_string()),
        },
        DocKind::AnimatedStill => match dlv_doc::decode_animation(&path) {
            Ok(anim) => {
                log::info!(
                    "t+{:>6.1}ms  decoded  animation {}x{} {} frames  {}",
                    crate::since_start_ms(),
                    anim.width,
                    anim.height,
                    anim.frames.len(),
                    path.display()
                );
                Msg::Loaded(path.clone(), Doc::Animated(Arc::new(anim)))
            }
            Err(e) => Msg::Failed(path.clone(), e.to_string()),
        },
        DocKind::Model => match dlv_doc::model::load_scene(&path) {
            Ok(scene) => {
                match &scene {
                    dlv_doc::Scene::Mesh(mesh) => log::info!(
                        "t+{:>6.1}ms  parsed  mesh {} triangles {} vertices  {}",
                        crate::since_start_ms(),
                        mesh.triangle_count(),
                        mesh.positions.len(),
                        path.display()
                    ),
                    dlv_doc::Scene::Path(toolpath) => log::info!(
                        "t+{:>6.1}ms  parsed  toolpath {} extrusions {} layers  {}",
                        crate::since_start_ms(),
                        toolpath.extrusions.len(),
                        toolpath.layer_count(),
                        path.display()
                    ),
                }
                Msg::Loaded(path.clone(), Doc::Model(Arc::new(scene)))
            }
            Err(e) => Msg::Failed(path.clone(), e.to_string()),
        },
        DocKind::Video | DocKind::Audio => match probe_temporal(&path, kind) {
            Ok(info) => Msg::Loaded(path.clone(), Doc::Temporal(info)),
            Err(e) => Msg::Failed(path.clone(), e),
        },
        // A vector document is opened by the *vector* worker, which
        // then owns it for as long as it is on screen (§4.4). Nothing
        // comes back on this thread; the `Loaded` for it is sent from
        // there, which is also what clears `in_flight`.
        DocKind::Pdf | DocKind::Svg | DocKind::Font => {
            return vectors.send(VecRequest::Open { path, kind }).is_ok();
        }
    };
    let wants_waveform =
        matches!(kind, DocKind::Audio) && matches!(msg, Msg::Loaded(_, Doc::Temporal(_)));
    // The probe already looked; nothing speculative opens a file to
    // find out whether it has a sleeve.
    let wants_cover = matches!(
        &msg,
        Msg::Loaded(_, Doc::Temporal(t)) if matches!(kind, DocKind::Audio) && t.has_cover_art
    );
    if tx.send(msg).is_err() {
        return false; // the app is gone
    }
    wake(waker);

    // The sleeve first, because it is the shorter of the two jobs and
    // the one there is a hole on screen waiting for. They are separate
    // threads, so this is an ordering of *starts*, not a queue.
    if wants_cover {
        spawn_cover(path.clone(), tx.clone(), waker.clone());
    }

    // The waveform is a full **second** decode pass over the whole
    // file (§4.6), and it used to run right here, on the worker, with
    // every later classify and decode queued behind it: opening one
    // podcast made the next three arrow keys wait on peaks nobody had
    // asked for. It gets a thread of its own instead. Spawned after the
    // `Loaded` above has been sent, so the file is on screen and
    // playable before its peaks are even started.
    if wants_waveform {
        spawn_waveform(path, tx.clone(), waker.clone());
    }
    true
}

/// **The waveform thread** — one per audio file that reaches the screen.
///
/// Transient rather than a standing worker: only a *requested* audio file wants
/// peaks (the preload policy defers temporal media), so these are as rare as
/// audio files someone opens, and a thread that exists for the length of one is
/// cheaper to reason about than a queue nobody would ever fill.
fn spawn_waveform(path: PathBuf, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>) {
    std::thread::spawn(
        move || match contain(&path, || load_waveform(&path)).and_then(|r| r) {
            Ok(w) => {
                log::info!(
                    "t+{:>6.1}ms  waveform  {} buckets  {}",
                    crate::since_start_ms(),
                    w.peaks.len(),
                    path.display()
                );
                if tx.send(Msg::Waveform(path, Arc::new(w))).is_ok() {
                    wake(&waker);
                }
            }
            Err(e) => log::warn!("waveform {}: {e}", path.display()),
        },
    );
}

/// How large a sleeve is worth keeping. A 3000×3000 cover is 36 MB of RGBA for
/// a picture that will never be drawn above about 600 points, and the decode
/// has a swscale pass in it either way, so the cap costs nothing and is taken
/// there rather than here.
const COVER_MAX_SIDE: u32 = 2048;

/// **The cover-art thread** — one per audio file that turns out to have a
/// sleeve, on exactly [`spawn_waveform`]'s terms.
///
/// Its own thread and not the decode worker's: this is an ffmpeg open plus a
/// JPEG decode plus a scale, which is short but not free, and the worker pool
/// is the thing the *next* arrow key is waiting on. Certainly not the frame —
/// the whole point of the flag on `TemporalInfo` is that the layout can settle
/// before any of this has run.
fn spawn_cover(path: PathBuf, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>) {
    std::thread::spawn(move || {
        let art = contain(&path, || {
            dv_media::cover_art(&path, Some(COVER_MAX_SIDE)).map_err(|e| e.to_string())
        });
        match art.and_then(|r| r) {
            Ok(Some(art)) => {
                log::info!(
                    "t+{:>6.1}ms  cover  {}×{}  {}",
                    crate::since_start_ms(),
                    art.width,
                    art.height,
                    path.display()
                );
                if tx.send(Msg::Cover(path, Arc::new(art))).is_ok() {
                    wake(&waker);
                }
            }
            // The probe said there was art and the decoder disagreed — a
            // truncated or unreadable sleeve. The view simply keeps its empty
            // slot; there is nothing to tell anyone.
            Ok(None) => log::debug!("cover {}: no decodable art", path.display()),
            Err(e) => log::warn!("cover {}: {e}", path.display()),
        }
    });
}

/// A file whose folder is to be listed, the listing it was opened from, and
/// the app's change count when it was asked for.
pub(crate) type Scan = (PathBuf, Option<Rows>, u64);

/// A listing that comes with its own order, which the arrows walk as it is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Rows {
    /// delightfile's file of rows (`dlv_doc::siblings::ROWS_ENV`), read on
    /// the scan worker.
    File(PathBuf),
    /// The files the command line named, folders already expanded.
    Named(Vec<PathBuf>),
}

/// The listing the launch file comes with: the command line's when it named
/// several paths, else the file delightfile left in `rows_env`.
fn launch_rows(named: Option<Vec<PathBuf>>, rows_env: Option<OsString>) -> Option<Rows> {
    match named {
        Some(files) => Some(Rows::Named(files)),
        None => rows_env.map(|file| Rows::File(PathBuf::from(file))),
    }
}

/// The files `path` is walked among, and whether that order came with them
/// rather than from the folder's sort.
fn listing(path: &Path, rows: Option<Rows>) -> (Vec<PathBuf>, bool) {
    let given = match rows {
        Some(Rows::File(file)) => dlv_doc::siblings::given_rows(&file, path),
        Some(Rows::Named(files)) => Some(files),
        None => None,
    };
    match given {
        Some(files) => (files, true),
        None => {
            let dir = path.parent().unwrap_or(Path::new("."));
            (dlv_doc::siblings::list(dir), false)
        }
    }
}

/// **The scan worker** — `read_dir` plus a Unicode-fold sort of every name in
/// it, which on a 20 000-file folder is tens of milliseconds and used to run in
/// `App::new`, *before the window existed* (§4.1). The app starts on a one-file
/// list and folds the real one in when it lands.
///
/// One thread served in order, because the answer only ever matters for the
/// folder currently on screen: a second scan means the first one's answer is
/// about somewhere the viewer has left, and the app drops it by its tag.
///
/// The file the viewer was started on may come with the listing it was opened
/// from (`dlv_doc::siblings::given_rows`) or the files the command line named,
/// which is then the answer.
fn spawn_scan_worker(requests: Receiver<Scan>, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>) {
    std::thread::spawn(move || {
        for (path, rows, mark) in requests {
            let t = Instant::now();
            let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
            // A listing that crashes its reader leaves the app on the list it
            // has, and still ends the scan.
            let Ok((files, given)) = contain(&path, || listing(&path, rows)) else {
                if tx.send(Msg::Unlisted).is_err() {
                    return;
                }
                wake(&waker);
                continue;
            };
            log::info!(
                "t+{:>6.1}ms  scanned  {} file(s) in {:.1}ms  {}",
                crate::since_start_ms(),
                files.len(),
                t.elapsed().as_secs_f32() * 1e3,
                dir.display()
            );
            let msg = Msg::Siblings {
                path,
                files,
                given,
                mark,
            };
            if tx.send(msg).is_err() {
                return;
            }
            wake(&waker);
        }
    });
}

/// **The warm-up** — the process-global back ends nobody has asked for yet.
///
/// The first PDF pays pdfium's dlopen and bind, and the first SVG — or the
/// first *text annotation*, which is drawn through resvg too — pays
/// `load_system_fonts` walking `/usr/share/fonts`. Both are `OnceLock`s behind
/// tens of milliseconds, so this is exactly the work their first real caller
/// would have done, moved off the keystroke that wanted it.
///
/// Silence is the whole contract. A machine with no `libpdfium.so` is in the
/// documented degraded mode (README), and the warm-up is not where it finds
/// that out: whatever fails here fails again, out loud, at the first PDF.
fn spawn_warmup() {
    std::thread::spawn(|| {
        // After the cold-start budget, not during it: the one thing this must
        // not do is take a core off the first decode.
        std::thread::sleep(WARM_DELAY);
        dlv_doc::vector::warm();
    });
}

/// Turn a decoded still into the exact buffer `load_texture` wants —
/// premultiplied, and shrunk first if the device cannot hold it.
///
/// `None` when the answer is not knowable yet: an image over [`SAFE_MAX_SIDE`]
/// decoded before the device has published its real limit would be guessing at
/// how much detail to throw away, and the UI thread knows by the time it draws.
/// (Also `None` for a buffer whose length does not match its dimensions, which
/// is a decoder bug — reporting it as "no ready pixels" keeps it a wrong
/// picture on the UI thread rather than a dead worker.)
fn prepare_texture(f: &Frame, max_side: Option<u32>) -> Option<egui::ColorImage> {
    let expected = (f.width as usize)
        .checked_mul(f.height as usize)?
        .checked_mul(4)?;
    if f.rgba.len() != expected {
        log::warn!(
            "still {}x{} has {} bytes, not {expected}",
            f.width,
            f.height,
            f.rgba.len()
        );
        return None;
    }
    let max = max_side.unwrap_or(SAFE_MAX_SIDE);
    let oversized = f.width > max || f.height > max;
    if oversized && max_side.is_none() {
        return None;
    }
    match fit_within(f.width, f.height, &f.rgba, max) {
        Some(small) => Some(egui::ColorImage::from_rgba_unmultiplied(
            [small.width() as usize, small.height() as usize],
            small.as_raw(),
        )),
        None => Some(egui::ColorImage::from_rgba_unmultiplied(
            [f.width as usize, f.height as usize],
            &f.rgba,
        )),
    }
}

/// Filtered downscale to fit `max` on the long side. `None` means it already
/// fits — the overwhelmingly common case, and no copy.
///
/// Catmull-Rom rather than the M0 nearest-neighbor stand-in: this path only
/// runs on images larger than the GPU's maximum texture side, which means the
/// shrink is severe, which is precisely where point sampling aliases into
/// glitter. It costs tens of milliseconds on an image that big — which is why
/// it lives on this side of the channel now, and not in `app::upload`.
pub(crate) fn fit_within(w: u32, h: u32, rgba: &[u8], max: u32) -> Option<image::RgbaImage> {
    if w <= max && h <= max {
        return None;
    }
    let src = image::RgbaImage::from_raw(w, h, rgba.to_vec())?;
    let scale = (max as f32 / w.max(h) as f32).min(1.0);
    let (nw, nh) = (
        ((w as f32 * scale) as u32).max(1),
        ((h as f32 * scale) as u32).max(1),
    );
    log::debug!("image {w}x{h} exceeds the {max}px texture limit; showing {nw}x{nh}");
    Some(image::imageops::resize(
        &src,
        nw,
        nh,
        image::imageops::FilterType::CatmullRom,
    ))
}

/// **The vector worker** (§4.4) — one thread, for the life of the process, that
/// owns every open PDF and SVG.
///
/// It is a thread of its own for two reasons. pdfium's bindings are a
/// process-global singleton whose handles must stay on the thread that created
/// them (`dlv_doc::vector::pdf`), so *some* thread has to be the pdfium thread.
/// And a re-render at density 4 takes tens of milliseconds; queued behind the
/// decode worker it would sit behind whatever still the app is speculatively
/// warming, and the sharp page would arrive late for no reason.
///
/// It holds exactly one document — the one being looked at. Opening another
/// drops the first: a quick look shows one file, and a parsed PDF is not
/// something to keep around for a folder someone is arrowing through.
fn spawn_vector_worker(
    requests: Receiver<VecRequest>,
    tx: Sender<Msg>,
    waker: Arc<OnceLock<Waker>>,
    passwords: Passwords,
) {
    std::thread::spawn(move || {
        let mut open: OpenVector = None;
        let mut search: Option<Search> = None;
        loop {
            // While a search runs, every other request still comes first: the
            // channel is asked before each page is searched.
            let request = if search.is_some() {
                match requests.try_recv() {
                    Ok(r) => Some(r),
                    Err(mpsc::TryRecvError::Empty) => None,
                    Err(mpsc::TryRecvError::Disconnected) => return,
                }
            } else {
                match requests.recv() {
                    Ok(r) => Some(r),
                    Err(_) => return,
                }
            };
            let request = match request {
                Some(VecRequest::Search { path, query, seq }) => {
                    let replaced = search.replace(Search {
                        path,
                        query,
                        seq,
                        next: 0,
                    });
                    if !search_ended(replaced, &tx, &waker) {
                        return;
                    }
                    continue;
                }
                Some(VecRequest::StopSearch) => {
                    if !search_ended(search.take(), &tx, &waker) {
                        return;
                    }
                    continue;
                }
                Some(r) => r,
                None => {
                    let Some(job) = search.as_mut() else { continue };
                    let path = job.path.clone();
                    let more = match contain(&path, || {
                        search_page(job, &mut open, &tx, &waker, &passwords)
                    }) {
                        Ok(Some(more)) => more,
                        Ok(None) => return, // the app is gone
                        Err(e) => {
                            log::warn!("search {}: {e}", path.display());
                            false
                        }
                    };
                    if !more && !search_ended(search.take(), &tx, &waker) {
                        return;
                    }
                    continue;
                }
            };
            let path = match &request {
                VecRequest::Open { path, .. }
                | VecRequest::Render { path, .. }
                | VecRequest::Text { path, .. }
                | VecRequest::Search { path, .. } => path.clone(),
                VecRequest::StopSearch => continue,
            };
            // A panic in a parser fails this request and drops the document,
            // whose state it may have left half-made; the worker carries on.
            match contain(&path, || {
                serve_vector(request, &mut open, &tx, &waker, &passwords)
            }) {
                Ok(true) => {}
                Ok(false) => return, // the app is gone
                Err(e) => {
                    open = None;
                    if !search_ended(search.take(), &tx, &waker) {
                        return;
                    }
                    if tx.send(Msg::Failed(path, e)).is_err() {
                        return;
                    }
                    wake(&waker);
                }
            }
        }
    });
}

/// Tell the app that `search`, if there was one, is over. `false` means the
/// app is gone.
fn search_ended(search: Option<Search>, tx: &Sender<Msg>, waker: &Arc<OnceLock<Waker>>) -> bool {
    let Some(job) = search else { return true };
    let done = Msg::SearchDone {
        path: job.path,
        seq: job.seq,
    };
    if tx.send(done).is_err() {
        return false;
    }
    wake(waker);
    true
}

/// A search the vector worker is part-way through.
struct Search {
    path: PathBuf,
    query: String,
    seq: u64,
    /// The next page to search.
    next: usize,
}

/// Search the next page of `job` and post what it found. `Some(true)` means
/// there are pages left, `Some(false)` that the search is over (finished, or
/// its document is no longer the one in hand), `None` that the app is gone.
fn search_page(
    job: &mut Search,
    open: &mut OpenVector,
    tx: &Sender<Msg>,
    waker: &Arc<OnceLock<Waker>>,
    passwords: &Passwords,
) -> Option<bool> {
    let Ok(doc) = hold(open, &job.path, passwords) else {
        return Some(false);
    };
    let count = doc.page_count();
    if job.next >= count {
        return Some(false);
    }
    let page = job.next;
    job.next += 1;
    let layer = doc.text(page);
    // A match with nothing to draw (only the spaces and line breaks pdfium
    // makes up) is not a match.
    let matches = layer
        .find(&job.query)
        .into_iter()
        .map(|range| layer.runs(range))
        .filter(|runs| !runs.is_empty())
        .collect();
    let found = Found {
        path: job.path.clone(),
        seq: job.seq,
        page,
        matches,
        has_text: !layer.is_empty(),
    };
    if tx.send(Msg::Found(found)).is_err() {
        return None;
    }
    wake(waker);
    Some(job.next < count)
}

/// The document the vector worker holds: its path, kind, and the parse.
type OpenVector = Option<(PathBuf, DocKind, Box<dyn dlv_doc::VectorDoc>)>;

/// Open `path` if it is not already the document in hand.
fn ensure<'a>(
    open: &'a mut OpenVector,
    path: &Path,
    kind: DocKind,
    passwords: &Passwords,
) -> Result<&'a dyn dlv_doc::VectorDoc, dlv_doc::DocError> {
    // **An `Open` request always re-reads the file**, even the one
    // already in hand. The worker keeps one document open so that
    // paging through it costs nothing, and that cache is exactly wrong
    // for the one thing that asks for a document by name a second
    // time: an **overwrite** (§6 M7), which rewrites the bytes under
    // the same path. Serving the copy in memory would draw the pages
    // as they were before they were saved, forever.
    {
        let t = Instant::now();
        let doc = open_vector(path, kind, passwords)?;
        log::info!(
            "t+{:>6.1}ms  vector-opened  {} page(s) in {:.1}ms  {}",
            crate::since_start_ms(),
            doc.page_count(),
            t.elapsed().as_secs_f32() * 1e3,
            path.display()
        );
        *open = Some((path.to_path_buf(), kind, doc));
    }
    match open {
        Some((_, _, doc)) => Ok(&**doc),
        None => Err(dlv_doc::DocError::Decode("vector document vanished".into())),
    }
}

/// The document at `path`: the one in hand, or opened (with its password,
/// if one worked) and put in hand.
fn hold<'a>(
    open: &'a mut OpenVector,
    path: &Path,
    passwords: &Passwords,
) -> Result<&'a dyn dlv_doc::VectorDoc, dlv_doc::DocError> {
    if !open.as_ref().is_some_and(|(p, _, _)| p == path) {
        let kind = dlv_doc::classify(path)?;
        let doc = open_vector(path, kind, passwords)?;
        *open = Some((path.to_path_buf(), kind, doc));
    }
    match open {
        Some((_, _, doc)) => Ok(&**doc),
        None => Err(dlv_doc::DocError::Decode("vector document vanished".into())),
    }
}

/// What a failed open is sent back as: its own message for a password, a
/// [`Msg::Failed`] for everything else.
fn open_failed(path: &Path, e: dlv_doc::DocError) -> Msg {
    match e {
        dlv_doc::DocError::Password => Msg::Locked(path.to_path_buf()),
        e => Msg::Failed(path.to_path_buf(), e.to_string()),
    }
}

/// The kind of the document at `path`: the one in hand's, or classified.
fn kind_of(open: &OpenVector, path: &Path) -> Result<DocKind, String> {
    match open {
        Some((p, k, _)) if *p == path => Ok(*k),
        _ => dlv_doc::classify(path).map_err(|e| e.to_string()),
    }
}

/// Answer one request for [`spawn_vector_worker`]. `false` means the app is
/// gone and the worker should stop.
fn serve_vector(
    request: VecRequest,
    open: &mut OpenVector,
    tx: &Sender<Msg>,
    waker: &Arc<OnceLock<Waker>>,
    passwords: &Passwords,
) -> bool {
    match request {
        VecRequest::Open { path, kind } => {
            let info = match ensure(open, &path, kind, passwords) {
                Ok(doc) => vector::info(doc, kind),
                Err(e) => {
                    let _ = tx.send(open_failed(&path, e));
                    wake(waker);
                    return true;
                }
            };
            let first = info.page_size(0);
            if tx
                .send(Msg::Loaded(path.clone(), Doc::Vector(Arc::new(info))))
                .is_err()
            {
                return false;
            }
            wake(waker);
            // Page 1 immediately, at the default fit: the app has a
            // real picture to show as soon as there is a window.
            let (w, h) = vector::raster_size(first, DEFAULT_FIT, 1);
            render_page(open, &path, kind, 0, w, h, tx, waker, passwords)
        }
        VecRequest::Render {
            path,
            page,
            width,
            height,
        } => {
            let kind = match kind_of(open, &path) {
                Ok(k) => k,
                Err(e) => {
                    let _ = tx.send(Msg::Failed(path, e));
                    wake(waker);
                    return true;
                }
            };
            render_page(open, &path, kind, page, width, height, tx, waker, passwords)
        }
        // The app asks after the page has rendered, so the document is
        // nearly always in hand; when another one was opened since, it is
        // opened again. A page that cannot be read has no text.
        VecRequest::Text { path, page } => {
            let layer = match hold(open, &path, passwords) {
                Ok(doc) => doc.text(page),
                Err(_) => Default::default(),
            };
            let layer = Arc::new(layer);
            if tx.send(Msg::Text { path, page, layer }).is_err() {
                return false;
            }
            wake(waker);
            true
        }
        VecRequest::Search { .. } | VecRequest::StopSearch => true,
    }
}

/// Rasterize one page and post it. `false` means the app is gone.
#[allow(clippy::too_many_arguments)]
fn render_page(
    open: &mut OpenVector,
    path: &Path,
    kind: DocKind,
    page: usize,
    width: u32,
    height: u32,
    tx: &Sender<Msg>,
    waker: &Arc<OnceLock<Waker>>,
    passwords: &Passwords,
) -> bool {
    let t = Instant::now();
    let rendered = match open {
        Some((p, _, doc)) if p == path => doc.render(page, width, height),
        _ => match open_vector(path, kind, passwords) {
            Ok(doc) => {
                let out = doc.render(page, width, height);
                *open = Some((path.to_path_buf(), kind, doc));
                out
            }
            Err(e) => Err(e),
        },
    };
    let msg = match rendered {
        Ok(image) => {
            log::info!(
                "t+{:>6.1}ms  vector-page  {} at {}x{} in {:.1}ms",
                crate::since_start_ms(),
                page + 1,
                image.width,
                image.height,
                t.elapsed().as_secs_f32() * 1e3
            );
            Msg::Page(
                path.to_path_buf(),
                PageRaster {
                    page,
                    requested: (width, height),
                    width: image.width,
                    height: image.height,
                    rgba: image.rgba,
                },
            )
        }
        Err(e) => open_failed(path, e),
    };
    if tx.send(msg).is_err() {
        return false;
    }
    wake(waker);
    true
}

fn probe_temporal(path: &Path, kind: DocKind) -> Result<TemporalInfo, String> {
    // A live stream's info is synthesized, not probed: the probe is a full
    // RTSP session against a camera that takes over a second per negotiation,
    // for answers that are constants (no duration, no chapters) or that the
    // real decoder learns seconds later anyway. Every consumer of the
    // dimensions guards on `width > 0`; `has_audio: true` costs nothing when
    // wrong — the audio thread reports "no audio" and stands down.
    if dv_media::is_stream_url(path) {
        return Ok(TemporalInfo {
            kind,
            duration_us: 0,
            has_video: matches!(kind, DocKind::Video),
            has_audio: true,
            width: 0,
            height: 0,
            orientation: Orientation::Normal,
            fps: (25, 1),
            chapters: Vec::new().into(),
            codecs: None,
            // A camera has no album. Hard `false` rather than a probe: this
            // whole branch exists to avoid opening the stream at all.
            has_cover_art: false,
        });
    }
    let info = dv_media::probe(path).map_err(|e| e.to_string())?;
    let has_video = info.video_codec.is_some() && matches!(kind, DocKind::Video);
    let has_audio = info.audio_codec.is_some();
    // The bar's label, in the order it reads: picture then sound.
    let codecs: Vec<String> = [info.video_codec.as_ref(), info.audio_codec.as_ref()]
        .into_iter()
        .flatten()
        .map(|c| c.to_uppercase())
        .collect();
    Ok(TemporalInfo {
        kind,
        codecs: (!codecs.is_empty()).then(|| codecs.join(" / ")),
        // A duration of zero is what every target computed from it collapses
        // to — the chapters, the trim, the scrub bar — so a container whose
        // *header* has no duration is asked again, of the streams themselves.
        // Plenty of files (a stream copy, anything still being written) have
        // lost the header value and kept the stream's.
        duration_us: info
            .duration_us
            .unwrap_or_else(|| stream_duration_us(path, has_video, has_audio)),
        has_video,
        has_audio,
        width: info.width.unwrap_or(0),
        height: info.height.unwrap_or(0),
        orientation: container_orientation(info.rotation, info.mirrored),
        fps: match (info.fps_num, info.fps_den) {
            (Some(n), Some(d)) if n > 0 && d > 0 => (n, d),
            _ => (25, 1),
        },
        chapters: info.chapters.into(),
        has_cover_art: info.has_cover_art,
    })
}

/// The container's display matrix as an [`Orientation`]: the mirror first,
/// then the clockwise quarter turns, which is the order the probe measured it
/// in. Anything that is not a quarter turn was already snapped by the probe.
fn container_orientation(rotation: u32, mirrored: bool) -> Orientation {
    let flip = if mirrored {
        Orientation::FlipH
    } else {
        Orientation::Normal
    };
    let turn = match rotation {
        90 => Orientation::Rotate90,
        180 => Orientation::Rotate180,
        270 => Orientation::Rotate270,
        _ => Orientation::Normal,
    };
    flip.then(turn)
}

/// The duration the *streams* report, for a container whose header has none —
/// the same second question the playback controller asks before it gives up on
/// a length (`dv-playback`'s `SetSource`). 0 when nobody knows.
///
/// The video open here is deliberately software-only (`VideoDecoder::open`):
/// this is a question about stream metadata and must not cost a
/// hardware-decoder probe on a worker thread.
fn stream_duration_us(path: &Path, has_video: bool, has_audio: bool) -> i64 {
    if has_video {
        let d = dv_media::VideoDecoder::open(path).map_or(0, |d| d.duration_us());
        if d > 0 {
            return d;
        }
    }
    if has_audio {
        return dv_media::AudioDecoder::open(path).map_or(0, |d| d.duration_us());
    }
    0
}

/// `dv_media::generate_waveform` writes a `waveform.pk`; the viewer wants the
/// peaks, not the file, so it uses a scratch path and reads it straight back.
/// (delightvideo keeps these in its content-hash cache; a quick look has no
/// project to key a cache off, and the pass is fast.)
fn load_waveform(path: &Path) -> Result<Waveform, String> {
    let scratch = crate::scratch_dir()?.join(waveform_scratch_name(path));
    let result = dv_media::generate_waveform(path, &scratch)
        .map_err(|e| e.to_string())
        .and_then(|_| Waveform::load(&scratch).map_err(|e| e.to_string()));
    let _ = std::fs::remove_file(&scratch);
    result
}

/// The scratch file's name, by a hash of the whole path: two files never
/// share one unless their paths do.
fn waveform_scratch_name(path: &Path) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    format!("waveform-{:016x}.pk", hasher.finish())
}

fn from_still(s: Still, kind: DocKind) -> Frame {
    Frame {
        width: s.width,
        height: s.height,
        rgba: s.rgba,
        orientation: s.orientation,
        kind,
        raw: None,
        profile: s.profile,
    }
}

/// Is there no libpdfium on this machine? That is a documented way to run
/// (README), so a test that has to open a PDF says it is skipped and returns.
#[cfg(test)]
pub(crate) fn no_pdfium() -> bool {
    let pdf = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/n-doc-3p.pdf");
    let missing = matches!(
        vector::open(&pdf, DocKind::Pdf, None),
        Err(e) if e.to_string().contains("libpdfium")
    );
    if missing {
        eprintln!("skipped: no pdfium");
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Paths of the same length used to share a waveform scratch file.
    #[test]
    fn waveform_scratch_files_are_named_by_the_whole_path() {
        let a = waveform_scratch_name(Path::new("/music/a.flac"));
        assert_eq!(a, waveform_scratch_name(Path::new("/music/a.flac")));
        assert_ne!(a, waveform_scratch_name(Path::new("/music/b.flac")));
        assert!(a.starts_with("waveform-") && a.ends_with(".pk"), "{a}");
    }

    /// One file opened from delightfile walks delightfile's listing, as it
    /// always has. Files named on the command line are walked in their order
    /// instead, whatever delightfile left behind.
    #[test]
    fn named_files_take_the_place_of_delightfiles_listing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().canonicalize().expect("canonical");
        for name in ["a.png", "b.png", "c.png", "d.png"] {
            std::fs::write(dir.join(name), b"x").expect("write");
        }
        let rows = dir.join("rows");
        let text = ["c.png", "a.png", "b.png"]
            .map(|name| format!("{}\0", dir.join(name).display()))
            .concat();
        std::fs::write(&rows, text).expect("write rows");
        let env = Some(OsString::from(&rows));
        let a = dir.join("a.png");

        // One file, the variable set: delightfile's order.
        let one = launch_rows(None, env.clone());
        assert_eq!(one, Some(Rows::File(rows.clone())));
        assert_eq!(
            listing(&a, one),
            (vec![dir.join("c.png"), a.clone(), dir.join("b.png")], true)
        );
        // One file, no variable: the folder's sort.
        assert_eq!(
            listing(&a, launch_rows(None, None)),
            (
                ["a.png", "b.png", "c.png", "d.png"]
                    .map(|n| dir.join(n))
                    .to_vec(),
                false
            )
        );
        // Several files: theirs, with the variable set or not.
        let named = vec![a.clone(), dir.join("d.png")];
        let several = launch_rows(Some(named.clone()), env);
        assert_eq!(several, Some(Rows::Named(named.clone())));
        assert_eq!(listing(&a, several), (named, true));
    }

    /// One develop at a time, and the newest wins: one asked for while
    /// another runs waits in the single slot, a second replaces it there
    /// before it ever starts, and the one running stops at its next stage
    /// and answers nothing. A cancel does the same with nothing to follow.
    #[test]
    fn develops_run_one_at_a_time_and_the_newest_wins() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        const WAIT: Duration = Duration::from_secs(10);
        const QUIET: Duration = Duration::from_millis(200);
        let running = Arc::new(AtomicUsize::new(0));
        let most = Arc::new(AtomicUsize::new(0));
        let (started_tx, started) = mpsc::channel::<PathBuf>();
        let (go, stage) = mpsc::channel::<()>();
        let stage = Mutex::new(stage);
        let (answer_tx, answers) = mpsc::channel::<(PathBuf, String)>();
        let (now, peak) = (running.clone(), most.clone());
        let develops = Develops::spawn(
            move |path: &Path, superseded: &dyn Fn() -> bool| {
                let n = now.fetch_add(1, SeqCst) + 1;
                peak.fetch_max(n, SeqCst);
                started_tx.send(path.to_path_buf()).expect("send");
                // One stage, as long as the test says it is.
                let _ = stage.lock().expect("stage").recv();
                let out = (!superseded()).then(|| format!("developed {}", path.display()));
                now.fetch_sub(1, SeqCst);
                out
            },
            move |path, answer| answer_tx.send((path, answer)).expect("send"),
        );
        let p = |name: &str| PathBuf::from(format!("/raws/{name}.CR2"));

        develops.request(&p("a"));
        assert_eq!(started.recv_timeout(WAIT).expect("a"), p("a"));
        develops.request(&p("b"));
        develops.request(&p("c"));
        go.send(()).expect("go");
        assert_eq!(
            started.recv_timeout(WAIT).expect("c"),
            p("c"),
            "b never started"
        );
        go.send(()).expect("go");
        assert_eq!(
            answers.recv_timeout(WAIT).expect("an answer"),
            (p("c"), "developed /raws/c.CR2".to_string())
        );
        assert!(
            answers.recv_timeout(QUIET).is_err(),
            "a was superseded and said nothing"
        );

        // A cancel stops the one running, and nothing answers.
        develops.request(&p("d"));
        assert_eq!(started.recv_timeout(WAIT).expect("d"), p("d"));
        develops.cancel();
        go.send(()).expect("go");
        assert!(answers.recv_timeout(QUIET).is_err());
        // …and drops the one waiting, which never starts.
        develops.request(&p("e"));
        assert_eq!(started.recv_timeout(WAIT).expect("e"), p("e"));
        develops.request(&p("f"));
        develops.cancel();
        go.send(()).expect("go");
        assert!(started.recv_timeout(QUIET).is_err(), "f never started");
        assert!(answers.recv_timeout(QUIET).is_err());

        // A request after all that is answered as ever.
        develops.request(&p("g"));
        assert_eq!(started.recv_timeout(WAIT).expect("g"), p("g"));
        go.send(()).expect("go");
        assert_eq!(answers.recv_timeout(WAIT).expect("g's answer").0, p("g"));
        assert_eq!(most.load(SeqCst), 1, "never two at once");
    }

    fn p(name: &str) -> PathBuf {
        PathBuf::from(name)
    }

    /// **The guarantee the pool exists for.** A warm neighbor queued a whole
    /// keystroke ago must never be handed out ahead of the file someone is
    /// looking at — which is exactly what the single arrival-ordered channel
    /// this replaced did.
    #[test]
    fn a_queued_warm_is_never_taken_before_a_queued_request() {
        let decode = Decode::default();
        // The order the app actually asks in: last file's neighbors, then this
        // file's request, then this file's neighbors.
        decode.push(p("prev.png"), true);
        decode.push(p("next.png"), true);
        decode.push(p("current.png"), false);
        decode.push(p("after.png"), true);

        assert_eq!(decode.take(), Some((p("current.png"), false)));
        // …and only then the warms, in the order they were asked for.
        assert_eq!(decode.take(), Some((p("prev.png"), true)));
        assert_eq!(decode.take(), Some((p("next.png"), true)));
        assert_eq!(decode.take(), Some((p("after.png"), true)));
    }

    /// Navigating onto a file that is already queued as a warm moves it lanes
    /// instead of leaving it behind the other warms — and it stops being
    /// speculative, which is what keeps the preload policy from answering a
    /// real navigation with `Deferred`.
    #[test]
    fn navigating_onto_a_queued_warm_promotes_it_out_of_the_warm_lane() {
        let decode = Decode::default();
        decode.push(p("a.png"), true);
        decode.push(p("b.mp4"), true);
        decode.push(p("c.png"), true);

        assert!(decode.promote(Path::new("b.mp4")));
        assert_eq!(
            decode.take(),
            Some((p("b.mp4"), false)),
            "and not a preload"
        );
        assert_eq!(decode.take(), Some((p("a.png"), true)));
        assert_eq!(decode.take(), Some((p("c.png"), true)));

        // Nothing to promote is not an error — it is the case where a worker
        // already has the file, which cannot be preempted.
        assert!(!decode.promote(Path::new("gone.png")));
    }

    /// Two workers park on the same condvar; closing the library has to release
    /// both of them, because a `Sender` going away is no longer the message.
    #[test]
    fn closing_releases_every_parked_worker() {
        let decode = Arc::new(Decode::default());
        let parked: Vec<_> = (0..DECODE_WORKERS)
            .map(|_| {
                let decode = decode.clone();
                std::thread::spawn(move || decode.take())
            })
            .collect();
        decode.close();
        for worker in parked {
            assert_eq!(worker.join().expect("worker"), None);
        }
        // And a worker that arrives after the close does not park at all.
        assert_eq!(decode.take(), None);
    }

    /// The texture limit is a fact only the app has, and the workers read it
    /// without one until it does.
    #[test]
    fn the_texture_limit_is_unknown_until_the_app_publishes_it() {
        let decode = Decode::default();
        assert_eq!(decode.max_side(), None);
        decode.max_side.store(16384, Ordering::Relaxed);
        assert_eq!(decode.max_side(), Some(16384));
    }

    fn opaque_frame(width: u32, height: u32) -> Frame {
        Frame {
            width,
            height,
            rgba: vec![200u8; width as usize * height as usize * 4],
            orientation: Orientation::Normal,
            kind: DocKind::Still,
            raw: None,
            profile: None,
        }
    }

    /// An image inside the limit is premultiplied on the worker at its own size,
    /// and one past the limit comes back already fitted — the two things
    /// `app::upload` used to do inside a frame.
    #[test]
    fn ready_pixels_are_premultiplied_and_fitted_on_the_worker() {
        let f = opaque_frame(64, 32);
        let image = prepare_texture(&f, Some(16384)).expect("ready");
        assert_eq!(image.size, [64, 32]);

        let big = opaque_frame(300, 100);
        let fitted = prepare_texture(&big, Some(128)).expect("ready");
        assert_eq!(fitted.size, [128, 42], "fitted to the long side");
    }

    /// Before the device has said anything, an oversized image is **left
    /// alone**: guessing at how much detail to throw away is worse than the one
    /// resample the UI thread can do once it knows the truth. Anything that fits
    /// inside `SAFE_MAX_SIDE` needs no guess and is prepared anyway.
    #[test]
    fn an_oversized_image_waits_for_the_real_limit_and_a_normal_one_does_not() {
        assert!(prepare_texture(&opaque_frame(SAFE_MAX_SIDE + 1, 4), None).is_none());
        assert!(prepare_texture(&opaque_frame(64, 64), None).is_some());
    }

    /// A buffer whose length does not match its dimensions is a decoder bug, and
    /// `ColorImage::from_rgba_unmultiplied` asserts on it. On a worker thread
    /// that assert is a decode that silently never arrives, so it is a `None`
    /// instead and the picture stays the UI thread's problem.
    #[test]
    fn a_mismatched_buffer_makes_no_ready_pixels_instead_of_killing_the_worker() {
        let mut f = opaque_frame(8, 8);
        f.rgba.truncate(17);
        assert!(prepare_texture(&f, Some(4096)).is_none());
    }

    /// Everything a worker sends arrives through one inbox, and the two things
    /// the library keeps for itself land where the app looks for them: the
    /// waveform in its own map (it is not a message the app acts on), and a
    /// still's ready pixels waiting for the upload that takes them.
    #[test]
    fn the_library_files_a_waveform_and_holds_ready_pixels_for_the_upload() {
        let mut lib = Library::start(None, None);
        let path = p("/tmp/does-not-need-to-exist.wav");
        let peaks = Arc::new(Waveform {
            meta: dv_media::WaveformMeta {
                sample_rate: 48_000,
                samples_per_bucket: 512,
                count: 2,
            },
            peaks: vec![(-40, 40), (-10, 10)],
        });
        let tx = lib.sender();
        tx.send(Msg::Waveform(path.clone(), peaks.clone()))
            .expect("send");
        tx.send(Msg::Ready(
            path.clone(),
            egui::ColorImage::from_rgba_unmultiplied([1, 1], &[1, 2, 3, 255]),
        ))
        .expect("send");

        let (messages, got) = lib.poll();
        assert!(got);
        assert_eq!(
            lib.waveform(&path).map(|w| w.peaks.len()),
            Some(2),
            "the peaks are cached where the audio view reads them"
        );
        // The waveform is passed on (it is what wakes the redraw); the ready
        // pixels are not a message at all.
        assert!(matches!(messages.as_slice(), [Msg::Waveform(_, _)]));
        assert!(lib.take_ready(&path).is_some());
        assert!(lib.take_ready(&path).is_none(), "taken, not borrowed");
    }

    /// A sleeve is filed exactly where a waveform is, keyed the same way and
    /// thrown away on the same two events — so the audio view never draws one
    /// song's picture over another's peaks.
    #[test]
    fn a_sleeve_is_filed_forwarded_and_evicted_like_a_waveform() {
        let mut lib = Library::start(None, None);
        let path = p("/tmp/does-not-need-to-exist.mp3");
        let art = Arc::new(dv_media::CoverArt {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 255, 255],
        });
        lib.sender()
            .send(Msg::Cover(path.clone(), art))
            .expect("send");

        let (messages, got) = lib.poll();
        assert!(got);
        assert_eq!(lib.cover(&path).map(|c| (c.width, c.height)), Some((2, 1)));
        // Forwarded as well as filed: the message is what starts the fade.
        assert!(matches!(messages.as_slice(), [Msg::Cover(_, _)]));

        // A prune that does not keep the file drops the picture with it.
        lib.prune(&[p("/tmp/somewhere-else.mp3")]);
        assert!(lib.cover(&path).is_none());

        // …and so does forgetting the file outright, which is what a rename or
        // an edit does.
        lib.sender()
            .send(Msg::Cover(
                path.clone(),
                Arc::new(dv_media::CoverArt {
                    width: 1,
                    height: 1,
                    rgba: vec![0, 0, 0, 255],
                }),
            ))
            .expect("send");
        lib.poll();
        assert!(lib.cover(&path).is_some());
        lib.forget(&path);
        assert!(lib.cover(&path).is_none());
    }

    fn thumb_frame(width: u32, height: u32) -> Arc<Frame> {
        Arc::new(opaque_frame(width, height))
    }

    /// The stand-in cache is bounded and **content-keyed**: four entries, oldest
    /// out, and an entry whose file has been written since is a miss rather than
    /// a picture of the file as it was.
    #[test]
    fn the_stand_in_cache_is_bounded_and_drops_a_rewritten_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths: Vec<PathBuf> = (0..THUMB_CAPACITY + 1)
            .map(|i| {
                let p = dir.path().join(format!("{i}.mp4"));
                std::fs::write(&p, b"x").expect("write");
                p
            })
            .collect();

        let mut thumbs = ThumbCache::default();
        for p in &paths {
            thumbs.put(p.clone(), thumb_frame(8, 8));
        }
        assert!(
            thumbs.get(&paths[0]).is_none(),
            "the oldest is out at the cap"
        );
        for p in &paths[1..] {
            assert!(thumbs.get(p).is_some(), "{} kept", p.display());
        }

        // An overwrite (§6 M7) moves the mtime, and the entry stops answering.
        let rewritten = &paths[1];
        std::thread::sleep(Duration::from_millis(10));
        std::fs::write(rewritten, b"different bytes").expect("write");
        assert!(thumbs.get(rewritten).is_none(), "stale bytes are a miss");
        // …and re-warming it takes the key with it.
        thumbs.put(rewritten.clone(), thumb_frame(8, 8));
        assert!(thumbs.get(rewritten).is_some());

        // The keep-set discipline the neighbor textures use.
        thumbs.retain(&[paths[2].clone()]);
        assert!(thumbs.get(&paths[2]).is_some());
        assert!(thumbs.get(rewritten).is_none(), "not in the keep-set");
    }

    /// A stand-in arriving on the channel is **filed on the way past**: the app
    /// is still told about it (it may be the file on screen, mid-crossfade), and
    /// a copy stays behind for the neighbor slot to draw on the next swipe.
    #[test]
    fn a_stand_in_is_both_delivered_and_kept() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("clip.mp4");
        std::fs::write(&path, b"x").expect("write");

        let mut lib = Library::start(None, None);
        lib.sender()
            .send(Msg::Placeholder(path.clone(), thumb_frame(160, 90)))
            .expect("send");
        let (messages, _) = lib.poll();
        assert!(matches!(messages.as_slice(), [Msg::Placeholder(p, _)] if *p == path));
        assert_eq!(
            lib.thumb(&path).map(|f| (f.width, f.height)),
            Some((160, 90)),
            "and kept for the neighbor slot"
        );
        // A file whose bytes changed under us is forgotten outright.
        lib.forget(&path);
        assert!(lib.thumb(&path).is_none());
    }

    /// **The warm lane's one pass per visit.** A neighbor that is not a still
    /// is warmed once and then left alone: the `Deferred` that ends the pass is
    /// what stops the next arrow key re-probing it, and a real request — someone
    /// looking at it — is the only thing that opens the question again.
    ///
    /// A *heavy* doc already in the cache is the exception, and the reason
    /// arrowing back to the video you just left is cheap: the probe is cached but
    /// no pixels are, so one more warm pass has a stand-in to fetch.
    #[test]
    fn a_warmed_neighbor_is_warmed_once_and_re_warmed_only_for_its_stand_in() {
        let still = Doc::Still(Arc::new(opaque_frame(4, 4)));
        let clip = Doc::Temporal(probed(1920, 1080));

        // Never seen: the ordinary warm.
        assert!(warm_admits(false, None, false));
        // Warmed already — the `Deferred` that ended the pass. Nothing reopens
        // the question but a real request, which clears it.
        assert!(!warm_admits(true, None, false));
        assert!(!warm_admits(true, Some(&clip), false));
        // Decoded: the pixels are here and there is nothing to fetch.
        assert!(!warm_admits(false, Some(&still), false));
        // A probed video (or a PDF's page shape) with no stand-in yet: one more
        // pass, which is what makes arrowing *back* onto it instant.
        assert!(warm_admits(false, Some(&clip), false));
        assert!(!warm_admits(false, Some(&clip), true), "it already has one");
    }

    /// The library's own gate agrees with the rule: a warmed path is not queued
    /// again, and being looked at is what opens it up.
    #[test]
    fn the_library_stops_re_warming_a_file_it_has_already_warmed() {
        let mut lib = Library::start(None, None);
        let clip = p("/tmp/delightviewer-warm-policy.mp4");
        lib.sender()
            .send(Msg::Deferred(clip.clone(), DocKind::Video))
            .expect("send");
        lib.poll();

        assert!(lib.deferred.contains_key(&clip), "the pass is on record");
        lib.preload(&clip);
        assert!(
            !lib.in_flight.contains(&clip),
            "and a second arrow key queues nothing"
        );
        // Being looked at is the only thing that opens the question again.
        lib.request(&clip);
        assert!(!lib.deferred.contains_key(&clip));
    }

    fn probed(width: u32, height: u32) -> TemporalInfo {
        TemporalInfo {
            kind: DocKind::Video,
            duration_us: 3_000_000,
            has_video: true,
            has_audio: false,
            width,
            height,
            orientation: Orientation::Normal,
            fps: (25, 1),
            chapters: Vec::new().into(),
            codecs: None,
            has_cover_art: false,
        }
    }

    /// A phone's portrait clip is a landscape frame with a `rotate=-90`, and
    /// the viewer's word for that is the EXIF word.
    #[test]
    fn the_container_turn_is_an_orientation() {
        assert_eq!(container_orientation(0, false), Orientation::Normal);
        assert_eq!(container_orientation(90, false), Orientation::Rotate90);
        assert_eq!(container_orientation(180, false), Orientation::Rotate180);
        assert_eq!(container_orientation(270, false), Orientation::Rotate270);
        assert_eq!(container_orientation(0, true), Orientation::FlipH);
        assert_eq!(
            container_orientation(90, true),
            Orientation::FlipH.then(Orientation::Rotate90)
        );
        assert_eq!(
            container_orientation(90, false).apply_to_size(1536, 2720),
            (2720, 1536)
        );
    }

    /// The warmed artifacts are pruned with the same `{0, ±1}` keep-set as
    /// everything else the library holds — a stand-in for a file two away is a
    /// picture nothing can reveal.
    #[test]
    fn warm_artifacts_are_pruned_with_the_keep_set() {
        let dir = tempfile::tempdir().expect("tempdir");
        let files: Vec<PathBuf> = ["prev.mp4", "cur.pdf", "next.mp4", "far.mp4"]
            .iter()
            .map(|n| {
                let p = dir.path().join(n);
                std::fs::write(&p, b"x").expect("write");
                p
            })
            .collect();
        let mut lib = Library::start(None, None);
        for f in &files {
            lib.thumbs.put(f.clone(), thumb_frame(8, 8));
        }
        lib.prune(&files[..3]);
        for f in &files[..3] {
            assert!(lib.thumb(f).is_some(), "{} is a neighbor", f.display());
        }
        assert!(lib.thumb(&files[3]).is_none(), "two away is gone");
    }

    /// A PDF's first page comes back at the default fit, opaque, and shaped like
    /// the page — which is what makes it usable both as the crossfade's stand-in
    /// and as the ghost slab's aspect.
    #[test]
    fn a_pdf_first_page_warms_at_the_default_fit() {
        let pdf = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/n-doc-3p.pdf");
        let Some(frame) = warm_first_page(&pdf, DocKind::Pdf, None) else {
            // No libpdfium is the documented degraded mode (README), and a warm
            // that finds nothing is a warm that costs nothing.
            eprintln!("skipped: no pdfium");
            return;
        };
        // The page's own size, through the same fit the vector worker's first
        // render uses — so the stand-in lands exactly where the real page will.
        let page = vector::open(&pdf, DocKind::Pdf, None)
            .expect("open")
            .page_size(0)
            .expect("page 1");
        assert_eq!(
            (frame.width, frame.height),
            vector::raster_size(page, DEFAULT_FIT, 1)
        );
        assert_eq!(frame.kind, DocKind::Pdf);
        assert_eq!(
            frame.rgba.len(),
            frame.width as usize * frame.height as usize * 4
        );
        assert!(
            frame.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255),
            "a page is paper: fully opaque, so unmultiplied and premultiplied \
             are the same bytes"
        );
    }
}
