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
#[derive(Debug, Clone, Copy)]
pub struct TemporalInfo {
    pub kind: DocKind,
    pub duration_us: i64,
    pub has_video: bool,
    pub has_audio: bool,
    pub width: u32,
    pub height: u32,
}

/// A decoded document, whatever kind it turned out to be.
#[derive(Clone)]
pub enum Doc {
    Still(Arc<Frame>),
    /// gif / apng / animated webp / avif sequence — loops, no transport (§1).
    Animated(Arc<Animation>),
    /// Video or audio: probed here, played by the controller.
    Temporal(TemporalInfo),
}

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
    pub fn start(first: &Path) -> Library {
        let (msg_tx, rx) = mpsc::channel();
        let (requests, req_rx) = mpsc::channel::<Request>();
        let waker: Arc<OnceLock<Waker>> = Arc::new(OnceLock::new());

        spawn_placeholder(first.to_path_buf(), msg_tx.clone(), waker.clone());
        spawn_worker(req_rx, msg_tx, waker.clone());

        let mut lib = Library {
            requests,
            rx,
            waker,
            cache: HashMap::new(),
            waveforms: HashMap::new(),
            in_flight: HashSet::new(),
            deferred: HashMap::new(),
            failed: HashMap::new(),
        };
        lib.request(first);
        lib
    }

    /// Hand the workers the event loop's doorbell. Set once, after the event
    /// loop exists — the workers start before it does (§4.1).
    pub fn set_waker(&self, waker: Waker) {
        let _ = self.waker.set(waker);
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
fn spawn_worker(requests: Receiver<Request>, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>) {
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
                DocKind::Video | DocKind::Audio => match probe_temporal(&path, kind) {
                    Ok(info) => Msg::Loaded(path.clone(), Doc::Temporal(info)),
                    Err(e) => Msg::Failed(path.clone(), e),
                },
                DocKind::Pdf => Msg::Failed(path.clone(), "PDF lands in M3".into()),
                DocKind::Svg => Msg::Failed(path.clone(), "SVG lands in M3".into()),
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

fn probe_temporal(path: &Path, kind: DocKind) -> Result<TemporalInfo, String> {
    let info = dv_media::probe(path).map_err(|e| e.to_string())?;
    Ok(TemporalInfo {
        kind,
        duration_us: info.duration_us.unwrap_or(0),
        has_video: info.video_codec.is_some() && matches!(kind, DocKind::Video),
        has_audio: info.audio_codec.is_some(),
        width: info.width.unwrap_or(0),
        height: info.height.unwrap_or(0),
    })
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
