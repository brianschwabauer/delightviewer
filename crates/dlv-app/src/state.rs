//! The decode pipeline: the cold start of §4.1, extended in M1 into a small
//! library that can be asked for *any* file and that keeps the neighbours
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
//! - **Preload is stills-only.** Warming a neighbour must never spin up a
//!   decoder, an audio device or a waveform pass for a file nobody is looking
//!   at — a folder of 4K video would have three decoders running to show one.
//!   A preloaded non-still is classified, recorded as *deferred*, and dropped;
//!   navigating to it re-requests it for real.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, OnceLock};
use std::time::Instant;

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
}

impl Frame {
    /// Display size, with the EXIF transform applied (§4.2 — to the *size*,
    /// never to the pixels).
    pub fn display_size(&self) -> (u32, u32) {
        self.orientation.apply_to_size(self.width, self.height)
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
    pub width: u32,
    pub height: u32,
    /// The video frame rate as a rational — what M5's rawvideo export pipe
    /// has to be told, and the only place the source's timing is known.
    pub fps: (u32, u32),
    /// The container's chapters, in source order; empty for most files.
    pub chapters: Arc<[dv_media::Chapter]>,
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
    /// worker into an indexed mesh or a list of extrusions, in millimetres,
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
    /// T1: yazi's cached preview, decoded. Orientation is already baked in by
    /// yazi, so this is always upright.
    Placeholder(PathBuf, Frame),
    /// T3: the real thing.
    Loaded(PathBuf, Doc),
    /// An audio file's peaks, which take a full decode pass and so arrive
    /// after the file itself is already on screen (§4.6).
    Waveform(PathBuf, Arc<Waveform>),
    /// A vector page, rasterized at the size the app asked for (§4.4).
    Page(PathBuf, PageRaster),
    /// Classified during a *preload* and deliberately not decoded: temporal
    /// media is too heavy to warm speculatively.
    Deferred(PathBuf, DocKind),
    /// Terminal for this file: nothing more will arrive.
    Failed(PathBuf, String),
}

/// How many decoded neighbours to hold on to. Three is the current file plus
/// one on each side — exactly what the preload fills, so nothing is ever
/// evicted just to be fetched again by the next arrow key.
const CACHE_CAPACITY: usize = 3;

/// One job for the decode worker.
struct Request {
    path: PathBuf,
    /// True when this file is only being warmed for a possible navigation.
    preload: bool,
}

/// The decode side of the app: a request channel out, results in, and a small
/// cache of what has already been decoded.
pub struct Library {
    requests: Sender<Request>,
    /// The vector worker's queue. Separate from the decode worker's because a
    /// 4× page render must never sit behind a speculative still preload — and
    /// because pdfium has to stay on one thread for its whole life (`pdf.rs`).
    vectors: Sender<VecRequest>,
    rx: Receiver<Msg>,
    waker: Arc<OnceLock<Waker>>,
    cache: HashMap<PathBuf, Doc>,
    waveforms: HashMap<PathBuf, Arc<Waveform>>,
    /// Requested and not yet answered — so a repeated navigation does not
    /// queue the same decode twice.
    in_flight: HashSet<PathBuf>,
    /// Classified by a preload and skipped on purpose (temporal media).
    deferred: HashMap<PathBuf, DocKind>,
    failed: HashMap<PathBuf, String>,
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
    pub fn start(first: Option<&Path>) -> Library {
        let (msg_tx, rx) = mpsc::channel();
        let (requests, req_rx) = mpsc::channel::<Request>();
        let (vectors, vec_rx) = mpsc::channel::<VecRequest>();
        let waker: Arc<OnceLock<Waker>> = Arc::new(OnceLock::new());

        if let Some(first) = first {
            spawn_placeholder(first.to_path_buf(), msg_tx.clone(), waker.clone());
        }
        spawn_vector_worker(vec_rx, msg_tx.clone(), waker.clone());
        spawn_worker(req_rx, msg_tx, vectors.clone(), waker.clone());

        let mut lib = Library {
            requests,
            vectors,
            rx,
            waker,
            cache: HashMap::new(),
            waveforms: HashMap::new(),
            in_flight: HashSet::new(),
            deferred: HashMap::new(),
            failed: HashMap::new(),
        };
        if let Some(first) = first {
            lib.request(first);
        }
        lib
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

    /// Ask for `path` unless it is already decoded, already queued, or already
    /// known to be undecodable. A file that a *preload* deferred is asked for
    /// again here: this call means someone is looking at it.
    pub fn request(&mut self, path: &Path) {
        self.deferred.remove(path);
        self.send(path, false);
    }

    /// Warm `path` in case navigation lands on it. Stills only — see the
    /// module docs.
    pub fn preload(&mut self, path: &Path) {
        if self.deferred.contains_key(path) {
            return;
        }
        self.send(path, true);
    }

    fn send(&mut self, path: &Path, preload: bool) {
        if self.cache.contains_key(path)
            || self.in_flight.contains(path)
            || self.failed.contains_key(path)
        {
            return;
        }
        self.in_flight.insert(path.to_path_buf());
        let _ = self.requests.send(Request {
            path: path.to_path_buf(),
            preload,
        });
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

    /// Forget everything known about `path` — after a rename or an edit, the
    /// bytes behind that name are not what we decoded.
    pub fn forget(&mut self, path: &Path) {
        self.cache.remove(path);
        self.waveforms.remove(path);
        self.failed.remove(path);
        self.deferred.remove(path);
        self.in_flight.remove(path);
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
                Msg::Waveform(path, w) => {
                    self.waveforms.insert(path.clone(), w.clone());
                    out.push(Msg::Waveform(path, w));
                }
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
                    self.failed.insert(path.clone(), e.clone());
                    out.push(Msg::Failed(path, e));
                }
                placeholder => out.push(placeholder),
            }
        }
        (out, got)
    }

    /// Evict everything that is not `keep`, oldest-irrelevant first. The cache
    /// is three entries; this is a retain, not an LRU.
    pub fn prune(&mut self, keep: &[PathBuf]) {
        self.waveforms.retain(|p, _| keep.contains(p));
        if self.cache.len() <= CACHE_CAPACITY {
            return;
        }
        self.cache.retain(|p, _| keep.contains(p));
    }
}

/// Ring the event loop's doorbell, if it has been hung yet.
fn wake(waker: &Arc<OnceLock<Waker>>) {
    if let Some(w) = waker.get() {
        w();
    }
}

/// **T1** — yazi's preview cache. Strictly best-effort (§4.1): a miss, a
/// stale entry, a different yazi, all just mean no placeholder.
fn spawn_placeholder(path: PathBuf, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>) {
    std::thread::spawn(move || {
        let t = Instant::now();
        let Some(bytes) = dlv_doc::yazi_cache::lookup(&path) else {
            log::debug!("yazi placeholder: miss ({:?})", t.elapsed());
            return;
        };
        let Ok(img) = image::load_from_memory(&bytes) else {
            log::debug!("yazi placeholder: cached file is not an image");
            return;
        };
        let rgba = img.to_rgba8();
        log::info!(
            "t+{:>6.1}ms  placeholder-decoded  {}x{}",
            crate::since_start_ms(),
            rgba.width(),
            rgba.height()
        );
        let _ = tx.send(Msg::Placeholder(
            path,
            Frame {
                width: rgba.width(),
                height: rgba.height(),
                rgba: rgba.into_raw(),
                orientation: Orientation::Normal,
                kind: DocKind::Still,
            },
        ));
        wake(&waker);
    });
}

/// **T2 + T3** — classify, then decode, for every file the app asks about.
/// They share a thread: classification reads the first 64 KiB the decoder is
/// about to read anyway, so splitting them would buy a page-cache hit and cost
/// a thread.
///
/// One worker, served in request order, is deliberate: the app always requests
/// the file it is *showing* before the neighbours it is merely preloading, so
/// a queue is already a priority queue.
fn spawn_worker(
    requests: Receiver<Request>,
    tx: Sender<Msg>,
    vectors: Sender<VecRequest>,
    waker: Arc<OnceLock<Waker>>,
) {
    std::thread::spawn(move || {
        for Request { path, preload } in requests {
            let kind = match dlv_doc::classify(&path) {
                Ok(k) => k,
                Err(e) => {
                    let _ = tx.send(Msg::Failed(path, e.to_string()));
                    wake(&waker);
                    continue;
                }
            };
            log::info!("t+{:>6.1}ms  classified  {kind:?}", crate::since_start_ms());

            // Preload policy (§6 M2): only stills are warmed speculatively.
            if preload && !matches!(kind, DocKind::Still) {
                let _ = tx.send(Msg::Deferred(path, kind));
                wake(&waker);
                continue;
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
                        Msg::Loaded(path.clone(), Doc::Still(Arc::new(from_still(still, kind))))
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
                    if vectors.send(VecRequest::Open { path, kind }).is_err() {
                        return;
                    }
                    continue;
                }
            };
            let wants_waveform = matches!(kind, DocKind::Audio)
                && matches!(msg, Msg::Loaded(_, Doc::Temporal(_)));
            if tx.send(msg).is_err() {
                return; // the app is gone
            }
            wake(&waker);

            // The waveform is a full audio decode pass (§4.6), so it happens
            // after the file is already on screen and playable.
            if wants_waveform {
                match load_waveform(&path) {
                    Ok(w) => {
                        log::info!(
                            "t+{:>6.1}ms  waveform  {} buckets  {}",
                            crate::since_start_ms(),
                            w.peaks.len(),
                            path.display()
                        );
                        if tx.send(Msg::Waveform(path.clone(), Arc::new(w))).is_err() {
                            return;
                        }
                        wake(&waker);
                    }
                    Err(e) => log::warn!("waveform {}: {e}", path.display()),
                }
            }
        }
    });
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
) {
    std::thread::spawn(move || {
        let mut open: Option<(PathBuf, DocKind, Box<dyn dlv_doc::VectorDoc>)> = None;

        // Open `path` if it is not already the document in hand.
        fn ensure<'a>(
            open: &'a mut Option<(PathBuf, DocKind, Box<dyn dlv_doc::VectorDoc>)>,
            path: &Path,
            kind: DocKind,
        ) -> Result<&'a dyn dlv_doc::VectorDoc, String> {
            // **An `Open` request always re-reads the file**, even the one
            // already in hand. The worker keeps one document open so that
            // paging through it costs nothing, and that cache is exactly wrong
            // for the one thing that asks for a document by name a second
            // time: an **overwrite** (§6 M7), which rewrites the bytes under
            // the same path. Serving the copy in memory would draw the pages
            // as they were before they were saved, forever.
            {
                let t = Instant::now();
                let doc = vector::open(path, kind).map_err(|e| e.to_string())?;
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
                None => Err("vector document vanished".into()),
            }
        }

        for request in requests {
            match request {
                VecRequest::Open { path, kind } => {
                    let info = match ensure(&mut open, &path, kind) {
                        Ok(doc) => vector::info(doc, kind),
                        Err(e) => {
                            let _ = tx.send(Msg::Failed(path, e));
                            wake(&waker);
                            continue;
                        }
                    };
                    let first = info.page_size(0);
                    if tx
                        .send(Msg::Loaded(
                            path.clone(),
                            Doc::Vector(Arc::new(info)),
                        ))
                        .is_err()
                    {
                        return;
                    }
                    wake(&waker);
                    // Page 1 immediately, at the default fit: the app has a
                    // real picture to show as soon as there is a window.
                    let (w, h) = vector::raster_size(first, DEFAULT_FIT, 1);
                    if !render_page(&mut open, &path, kind, 0, w, h, &tx, &waker) {
                        return;
                    }
                }
                VecRequest::Render {
                    path,
                    page,
                    width,
                    height,
                } => {
                    let kind = match &open {
                        Some((p, k, _)) if *p == path => *k,
                        _ => match dlv_doc::classify(&path) {
                            Ok(k) => k,
                            Err(e) => {
                                let _ = tx.send(Msg::Failed(path, e.to_string()));
                                wake(&waker);
                                continue;
                            }
                        },
                    };
                    if !render_page(&mut open, &path, kind, page, width, height, &tx, &waker) {
                        return;
                    }
                }
            }
        }
    });
}

/// Rasterize one page and post it. `false` means the app is gone.
#[allow(clippy::too_many_arguments)]
fn render_page(
    open: &mut Option<(PathBuf, DocKind, Box<dyn dlv_doc::VectorDoc>)>,
    path: &Path,
    kind: DocKind,
    page: usize,
    width: u32,
    height: u32,
    tx: &Sender<Msg>,
    waker: &Arc<OnceLock<Waker>>,
) -> bool {
    let t = Instant::now();
    let rendered = match open {
        Some((p, _, doc)) if p == path => doc.render(page, width, height),
        _ => match vector::open(path, kind) {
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
        Err(e) => Msg::Failed(path.to_path_buf(), e.to_string()),
    };
    if tx.send(msg).is_err() {
        return false;
    }
    wake(waker);
    true
}

fn probe_temporal(path: &Path, kind: DocKind) -> Result<TemporalInfo, String> {
    let info = dv_media::probe(path).map_err(|e| e.to_string())?;
    let has_video = info.video_codec.is_some() && matches!(kind, DocKind::Video);
    let has_audio = info.audio_codec.is_some();
    Ok(TemporalInfo {
        kind,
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
        fps: match (info.fps_num, info.fps_den) {
            (Some(n), Some(d)) if n > 0 && d > 0 => (n, d),
            _ => (25, 1),
        },
        chapters: info.chapters.into(),
    })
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
    let scratch = std::env::temp_dir().join(format!(
        "delightviewer-{}-{:x}.pk",
        std::process::id(),
        path.as_os_str().len()
    ));
    let result = dv_media::generate_waveform(path, &scratch)
        .map_err(|e| e.to_string())
        .and_then(|_| Waveform::load(&scratch).map_err(|e| e.to_string()));
    let _ = std::fs::remove_file(&scratch);
    result
}

fn from_still(s: Still, kind: DocKind) -> Frame {
    Frame {
        width: s.width,
        height: s.height,
        rgba: s.rgba,
        orientation: s.orientation,
        kind,
    }
}
