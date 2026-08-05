//! The cold-start pipeline (§4.1) and the tiny bit of state a view-only
//! milestone needs.
//!
//! Both workers are spawned *before* the window exists, so the placeholder
//! JPEG and the real decode are already in flight while wgpu is still picking
//! an adapter. Whichever finishes first is what the first frame shows.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Instant;

use dlv_doc::{DocKind, Orientation, Still};

/// Pixels ready to become a texture.
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub orientation: Orientation,
}

impl From<Still> for Frame {
    fn from(s: Still) -> Frame {
        Frame {
            width: s.width,
            height: s.height,
            rgba: s.rgba,
            orientation: s.orientation,
        }
    }
}

/// What a worker sends back to the event loop.
pub enum Msg {
    /// T1: yazi's cached preview, decoded. Orientation is already baked in by
    /// yazi, so this is always upright.
    Placeholder(Frame),
    /// T3: the real thing.
    Loaded(Frame),
    /// Terminal: nothing will arrive. The message is shown in the window.
    Failed(String),
}

/// The receiving end of the cold-start pipeline.
pub struct Loader {
    pub rx: Receiver<Msg>,
}

/// Spawn T1 (placeholder) and T2/T3 (classify + decode) for `path`. Returns
/// immediately; the window is created while these run (§4.1).
pub fn start(path: &Path) -> Loader {
    let (tx, rx) = mpsc::channel();
    spawn_placeholder(path.to_path_buf(), tx.clone());
    spawn_decode(path.to_path_buf(), tx);
    Loader { rx }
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
        let _ = tx.send(Msg::Placeholder(Frame {
            width: rgba.width(),
            height: rgba.height(),
            rgba: rgba.into_raw(),
            orientation: Orientation::Normal,
        }));
    });
}

/// **T2 + T3** — classify, then decode. They share a thread: classification
/// reads the first 64 KiB the decoder is about to read anyway, so splitting
/// them would buy a page-cache hit and cost a thread.
fn spawn_decode(path: PathBuf, tx: Sender<Msg>) {
    std::thread::spawn(move || {
        let kind = match dlv_doc::classify(&path) {
            Ok(k) => k,
            Err(e) => {
                let _ = tx.send(Msg::Failed(e.to_string()));
                return;
            }
        };
        log::info!("t+{:>6.1}ms  classified  {kind:?}", crate::since_start_ms());

        // M0 is the still slice (§6); everything else is classified and then
        // politely declined until its milestone lands.
        match kind {
            DocKind::Still => match dlv_doc::decode_still(&path) {
                Ok(still) => {
                    log::info!(
                        "t+{:>6.1}ms  decoded  {}x{} {:?}",
                        crate::since_start_ms(),
                        still.width,
                        still.height,
                        still.orientation
                    );
                    let _ = tx.send(Msg::Loaded(still.into()));
                }
                Err(e) => {
                    let _ = tx.send(Msg::Failed(e.to_string()));
                }
            },
            DocKind::AnimatedStill => {
                let _ = tx.send(Msg::Failed("animated stills land in M2".into()));
            }
            DocKind::Video => {
                let _ = tx.send(Msg::Failed("video lands in M2".into()));
            }
            DocKind::Audio => {
                let _ = tx.send(Msg::Failed("audio lands in M2".into()));
            }
            DocKind::Pdf => {
                let _ = tx.send(Msg::Failed("PDF lands in M3".into()));
            }
            DocKind::Svg => {
                let _ = tx.send(Msg::Failed("SVG lands in M3".into()));
            }
        }
    });
}
