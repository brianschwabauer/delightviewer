//! The decode pipeline: the cold start of §4.1, extended in M1 into a small
//! library that can be asked for *any* file and that keeps the neighbours
//! warm.
//!
//! Both cold-start workers still run before the window exists, so the
//! placeholder JPEG and the real decode are already in flight while wgpu is
//! picking an adapter. What M1 adds is a request channel: sibling navigation
//! asks for the next file, and — the moment the current one lands — for the
//! two files on either side of it, so `→` `→` `→` through a folder never waits
//! on a decode it could have done during the pause.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

use dlv_doc::{DocKind, Orientation, Still};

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

/// What a worker sends back to the event loop.
pub enum Msg {
    /// T1: yazi's cached preview, decoded. Orientation is already baked in by
    /// yazi, so this is always upright.
    Placeholder(PathBuf, Frame),
    /// T3: the real thing.
    Loaded(PathBuf, Arc<Frame>),
    /// Terminal for this file: nothing more will arrive.
    Failed(PathBuf, String),
}

/// How many decoded neighbours to hold on to. Three is the current file plus
/// one on each side — exactly what the preload fills, so nothing is ever
/// evicted just to be fetched again by the next arrow key.
const CACHE_CAPACITY: usize = 3;

/// The decode side of the app: a request channel out, results in, and a small
/// cache of what has already been decoded.
pub struct Library {
    requests: Sender<PathBuf>,
    rx: Receiver<Msg>,
    cache: HashMap<PathBuf, Arc<Frame>>,
    /// Requested and not yet answered — so a repeated navigation does not
    /// queue the same decode twice.
    in_flight: HashSet<PathBuf>,
    failed: HashMap<PathBuf, String>,
}

impl Library {
    /// Start the pipeline for `first` (§4.1): T1 on its own thread, T2/T3 on
    /// the worker that will go on serving every later request.
    pub fn start(first: &Path) -> Library {
        let (msg_tx, rx) = mpsc::channel();
        let (requests, req_rx) = mpsc::channel::<PathBuf>();

        spawn_placeholder(first.to_path_buf(), msg_tx.clone());
        spawn_worker(req_rx, msg_tx);

        let mut lib = Library {
            requests,
            rx,
            cache: HashMap::new(),
            in_flight: HashSet::new(),
            failed: HashMap::new(),
        };
        lib.request(first);
        lib
    }

    /// Ask for `path` unless it is already decoded, already queued, or already
    /// known to be undecodable.
    pub fn request(&mut self, path: &Path) {
        if self.cache.contains_key(path)
            || self.in_flight.contains(path)
            || self.failed.contains_key(path)
        {
            return;
        }
        self.in_flight.insert(path.to_path_buf());
        let _ = self.requests.send(path.to_path_buf());
    }

    /// Forget everything known about `path` — after a rename or an edit, the
    /// bytes behind that name are not what we decoded.
    pub fn forget(&mut self, path: &Path) {
        self.cache.remove(path);
        self.failed.remove(path);
        self.in_flight.remove(path);
    }

    pub fn get(&self, path: &Path) -> Option<&Arc<Frame>> {
        self.cache.get(path)
    }

    pub fn error(&self, path: &Path) -> Option<&str> {
        self.failed.get(path).map(|s| s.as_str())
    }

    /// Is `path` still being worked on? Drives the "bound the wait" repaint
    /// policy in `app.rs`.
    pub fn is_loading(&self, path: &Path) -> bool {
        self.in_flight.contains(path)
    }

    /// Drain the worker channel into the cache, handing back the placeholders
    /// (which the app treats specially) and whether anything arrived at all.
    pub fn poll(&mut self) -> (Vec<Msg>, bool) {
        let mut out = Vec::new();
        let mut got = false;
        while let Ok(msg) = self.rx.try_recv() {
            got = true;
            match msg {
                Msg::Loaded(path, frame) => {
                    self.in_flight.remove(&path);
                    self.cache.insert(path.clone(), frame.clone());
                    out.push(Msg::Loaded(path, frame));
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
        if self.cache.len() <= CACHE_CAPACITY {
            return;
        }
        self.cache.retain(|p, _| keep.contains(p));
    }
}

/// **T1** — yazi's preview cache. Strictly best-effort (§4.1): a miss, a
/// stale entry, a different yazi, all just mean no placeholder.
fn spawn_placeholder(path: PathBuf, tx: Sender<Msg>) {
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
fn spawn_worker(requests: Receiver<PathBuf>, tx: Sender<Msg>) {
    std::thread::spawn(move || {
        for path in requests {
            let kind = match dlv_doc::classify(&path) {
                Ok(k) => k,
                Err(e) => {
                    let _ = tx.send(Msg::Failed(path, e.to_string()));
                    continue;
                }
            };
            log::info!("t+{:>6.1}ms  classified  {kind:?}", crate::since_start_ms());

            // M1 is still the still slice (§6); everything else is classified
            // and then politely declined until its milestone lands.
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
                        Msg::Loaded(path.clone(), Arc::new(from_still(still, kind)))
                    }
                    Err(e) => Msg::Failed(path.clone(), e.to_string()),
                },
                DocKind::AnimatedStill => {
                    Msg::Failed(path.clone(), "animated stills land in M2".into())
                }
                DocKind::Video => Msg::Failed(path.clone(), "video lands in M2".into()),
                DocKind::Audio => Msg::Failed(path.clone(), "audio lands in M2".into()),
                DocKind::Pdf => Msg::Failed(path.clone(), "PDF lands in M3".into()),
                DocKind::Svg => Msg::Failed(path.clone(), "SVG lands in M3".into()),
            };
            if tx.send(msg).is_err() {
                return; // the app is gone
            }
        }
    });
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
