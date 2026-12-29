//! The metadata reader: a worker thread that reads each file's facts in two
//! halves, the cache it shares with the UI thread, and the `App` methods that
//! ask it and decide when the info bar and details panel are shown.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex};

use dlv_doc::meta::RichMeta;
use dlv_doc::{DocKind, Meta};

use super::App;

/// The `i` bar's facts, off the event loop — **in two halves**.
///
/// A whole `Meta` looks cheap and is not: a `stat`, a 64 KiB head read, an EXIF
/// parse — and for a TIFF-based camera RAW the EXIF reader takes the *whole
/// file* into memory to find its way around, which on a 60 MB frame is tens of
/// milliseconds of the swipe crossfade that was supposed to be the smoothest
/// thing in the app. A font pays for a face parse on top.
///
/// So a read answers **twice**. The cheap half ([`Meta::read_cheap`]) is the
/// `stat` and the head, it is microseconds, and it carries six of the bar's
/// eight fields — so the bar is drawn on the frame after the arrow key rather
/// than two or three frames later, which is what the blank strip between two
/// files used to be. The expensive half ([`RichMeta`]) lands on top of it and
/// **merges**: nothing is taken back and the bar never blanks in between.
///
/// One request at a time and the newest wins: fast navigation through a folder
/// asks for a dozen files and only ever wants the last one, so results are
/// stamped with the sequence they were asked at and anything older than what
/// has already landed is dropped. Both halves of one request carry the *same*
/// sequence, and the worker is a single thread taking jobs in order, so the
/// cheap answer to a newer question can never be undone by the rich answer to
/// an older one. The path is checked as well, because a number can only order
/// requests and the *file* is what the bar is about.
pub(super) struct MetaReader {
    tx: Sender<MetaJob>,
    rx: Receiver<(u64, Meta)>,
    /// What the worker has already read, **shared with it** (2026-08-10). The
    /// worker's own memory used to be private, so an arrow key back onto a file
    /// whose facts were already in hand still cost a round trip — ask, answer,
    /// wake, poll — and the bar was undrawn for the frame in between. The UI
    /// thread reads this inside the frame instead ([`MetaReader::cached`]) and
    /// the hit is on screen with the first frame of the crossfade.
    cache: Arc<Mutex<MetaCache>>,
    seq: u64,
    landed: u64,
    /// What has been asked for. A draw that wants the bar asks every frame;
    /// this is what makes the second and later asks free.
    asked: Option<MetaAsk>,
    /// The file whose neighbors have already been handed over, and whether
    /// they were asked for richly. Recorded so the prefetch happens once per
    /// file rather than once per frame — and again if the info bar comes on,
    /// which is when the expensive half of a neighbor's facts starts being
    /// worth reading ahead.
    prefetched: Option<(PathBuf, bool)>,
}

/// What a read is identified by, app-side.
#[derive(Clone, PartialEq)]
pub(super) struct MetaAsk {
    pub(super) path: PathBuf,
    pub(super) kind: Option<DocKind>,
    pub(super) dimensions: Option<(u32, u32)>,
    /// What the app already knows an unnameable container is — "H264 / AAC",
    /// off the probe that opened it. Present so `dlv-doc` never runs a second
    /// probe of a file ffmpeg has already been asked about (`Meta::with_doc`).
    pub(super) format: Option<String>,
    /// The color profile the decode found, when it is not sRGB — only the
    /// document's own ask knows it (`Meta::with_profile`).
    pub(super) profile: Option<String>,
}

enum MetaJob {
    Read {
        seq: u64,
        ask: MetaAsk,
        /// Is the expensive half wanted? False only for a neighbor read ahead
        /// with the info bar down — nothing on screen is about to want its
        /// EXIF.
        rich: bool,
        /// A neighbor, read to fill the cache and **not** to be drawn: the
        /// answer is kept and nothing is sent back, because the bar it would
        /// land on belongs to a file nobody has navigated to.
        prefetch: bool,
    },
    /// Drop what is held about this file. It travels down the same channel as
    /// the reads so it cannot overtake one — an invalidation that arrived
    /// before the read it was meant to cancel would put the stale answer
    /// straight back.
    Forget(PathBuf),
}

/// How many files' facts are kept. Eight is two screens of arrowing back and
/// forth over the same handful of frames, which is the motion this exists for;
/// the entries are a few hundred bytes each, so the cap is about restraint
/// rather than about memory.
const META_CACHE: usize = 8;

/// One file's two halves, as they were when the file last had this timestamp.
struct MetaEntry {
    path: PathBuf,
    /// The modification time the halves below were read at. **It is half the
    /// key**: a save or an overwrite moves it, so a rewritten file misses and
    /// is read again without anybody having to remember to say so.
    stamp: Option<std::time::SystemTime>,
    /// The file's own facts — no kind and no dimensions, because those are
    /// facts about what the app *decoded* and they go back on per ask
    /// (`Meta::with_doc`).
    cheap: Meta,
    rich: Option<RichMeta>,
}

/// The worker's own memory of what it has already read (§6 M1, revised
/// 2026-08-10).
///
/// Arrowing back one file used to re-read everything, EXIF included — which is
/// the *most* likely navigation there is, and on a folder of RAWs it was the
/// expensive one twice. Youngest at the back, oldest evicted from the front.
#[derive(Default)]
struct MetaCache {
    entries: Vec<MetaEntry>,
}

/// One entry's two halves, as they come out of the cache: the cheap one always,
/// the expensive one when it has been read.
type Held = (Meta, Option<RichMeta>);

/// The modification time half of the key. A `stat`, so it belongs on the worker
/// thread — see [`MetaCache::any`] for what the UI thread does instead.
fn stamp_of(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

impl MetaCache {
    /// What is held about `path` as it is *now* — both halves of the key. Youngest
    /// at the back, so a hit also makes it the last thing evicted.
    ///
    /// **Nothing here touches the disk**, deliberately: this runs under a lock
    /// the UI thread takes inside its frame, so the `stat` is the caller's to do
    /// and the head read happens between calls rather than during one.
    fn held(&mut self, path: &Path, stamp: Option<std::time::SystemTime>) -> Option<Held> {
        let i = self
            .entries
            .iter()
            .position(|e| e.path == path && e.stamp == stamp)?;
        let entry = self.entries.remove(i);
        let held = (entry.cheap.clone(), entry.rich.clone());
        self.entries.push(entry);
        Some(held)
    }

    /// What is held about `path` **at any timestamp** — the UI thread's peek.
    ///
    /// It skips the timestamp because the timestamp is a `stat`, and this is
    /// called from inside the frame that a navigation is being drawn on. The
    /// worker's own ask is checking it in parallel, so a file that changed under
    /// the app shows one frame of the facts it had a moment ago and is then
    /// corrected — against a bar that was not drawn at all, which is the bug
    /// this exists for.
    fn any(&self, path: &Path) -> Option<Held> {
        let entry = self.entries.iter().rev().find(|e| e.path == path)?;
        Some((entry.cheap.clone(), entry.rich.clone()))
    }

    /// A freshly read cheap half, and the room for it: any copy at another
    /// timestamp is no longer about this file, and the oldest goes when full.
    fn put(&mut self, path: &Path, stamp: Option<std::time::SystemTime>, cheap: Meta) {
        self.entries.retain(|e| e.path != path);
        if self.entries.len() >= META_CACHE {
            self.entries.remove(0);
        }
        self.entries.push(MetaEntry {
            path: path.to_path_buf(),
            stamp,
            cheap,
            rich: None,
        });
    }

    /// The expensive half, onto the entry it was read for. Silently dropped when
    /// there is no such entry any more — the file was renamed or evicted while
    /// its EXIF was being parsed, and an answer about a file this no longer
    /// holds would be putting a forgotten one back.
    fn put_rich(&mut self, path: &Path, stamp: Option<std::time::SystemTime>, rich: RichMeta) {
        if let Some(entry) = self
            .entries
            .iter_mut()
            .find(|e| e.path == path && e.stamp == stamp)
        {
            entry.rich = Some(rich);
        }
    }

    /// Drop whatever is held about `path`, at any timestamp — the file was
    /// renamed, saved over or thrown away, and the app said so.
    fn forget(&mut self, path: &Path) {
        self.entries.retain(|e| e.path != path);
    }
}

impl MetaReader {
    fn new(waker: crate::state::Waker) -> MetaReader {
        let (tx, jobs) = std::sync::mpsc::channel::<MetaJob>();
        let (done, rx) = std::sync::mpsc::channel();
        let cache = Arc::new(Mutex::new(MetaCache::default()));
        let held_cache = Arc::clone(&cache);
        std::thread::spawn(move || {
            // Every hold on this lock is a `Vec` scan and a few hundred bytes of
            // copy — **never a read**, because the UI thread takes the same lock
            // in the middle of drawing a frame and a hold that waited on the
            // disk would be the stall the cache was built to prevent.
            for job in jobs {
                let (seq, ask, rich, prefetch) = match job {
                    MetaJob::Forget(path) => {
                        if let Ok(mut cache) = held_cache.lock() {
                            cache.forget(&path);
                        }
                        continue;
                    }
                    MetaJob::Read {
                        seq,
                        ask,
                        rich,
                        prefetch,
                    } => (seq, ask, rich, prefetch),
                };
                if ask.path.as_os_str().is_empty() {
                    continue;
                }
                // A reader that panics on this file costs its facts, not the
                // worker: the bar keeps what it already has.
                let served = crate::state::contain(&ask.path, || {
                    // The `stat` first, off the lock: the timestamp is the other
                    // half of the key, so it has to be known before the lookup it
                    // decides.
                    let stamp = stamp_of(&ask.path);
                    let held = held_cache
                        .lock()
                        .ok()
                        .and_then(|mut c| c.held(&ask.path, stamp));
                    let (cheap, mut have) = match held {
                        Some((cheap, have)) => (cheap, have),
                        None => {
                            let cheap = Meta::read_cheap(&ask.path);
                            if let Ok(mut cache) = held_cache.lock() {
                                cache.put(&ask.path, stamp, cheap.clone());
                            }
                            (cheap, None)
                        }
                    };
                    let mut meta = cheap
                        .clone()
                        .with_doc(ask.kind, ask.dimensions, ask.format.as_deref())
                        .with_profile(ask.profile.as_deref());
                    // The cheap answer goes out on its own **unless the expensive
                    // half is already in hand** — an arrow key back onto a file
                    // read a moment ago has the whole story to tell, and telling it
                    // in two messages would relayout the bar for nothing.
                    if !prefetch && !(rich && have.is_some()) {
                        if done.send((seq, meta.clone())).is_err() {
                            return false;
                        }
                        waker();
                    }
                    if rich {
                        let full = match have.take() {
                            Some(r) => r,
                            None => {
                                let r =
                                    RichMeta::read(&ask.path, cheap.family, meta.format.is_empty());
                                if let Ok(mut cache) = held_cache.lock() {
                                    cache.put_rich(&ask.path, stamp, r.clone());
                                }
                                r
                            }
                        };
                        meta.merge(full);
                        if !prefetch {
                            if done.send((seq, meta)).is_err() {
                                return false;
                            }
                            waker();
                        }
                    }
                    true
                });
                if served == Ok(false) {
                    return; // the app is gone
                }
            }
        });
        MetaReader {
            tx,
            rx,
            cache,
            seq: 0,
            landed: 0,
            asked: None,
            prefetched: None,
        }
    }

    /// The answer **now**, on the UI thread, if the worker has already read this
    /// file — a neighbor it read ahead, or one this session has been on before.
    ///
    /// This is the other half of what killed the flash. Asking earlier was not
    /// enough: a hit still went ask → answer → wake → poll, so the frame the
    /// arrow key landed on had no `Meta` and the bar was not drawn on it. Since
    /// both neighbors are read ahead, arrow navigation is nearly always a hit
    /// here and the bar simply never changes state.
    fn cached(&self, ask: &MetaAsk) -> Option<Meta> {
        let (cheap, rich) = self.cache.lock().ok()?.any(&ask.path)?;
        let mut meta = cheap
            .with_doc(ask.kind, ask.dimensions, ask.format.as_deref())
            .with_profile(ask.profile.as_deref());
        if let Some(rich) = rich {
            meta.merge(rich);
        }
        Some(meta)
    }

    /// Ask for `ask`, unless it is already the outstanding question.
    fn request(&mut self, ask: MetaAsk) {
        if self.asked.as_ref() == Some(&ask) {
            return;
        }
        self.seq += 1;
        let _ = self.tx.send(MetaJob::Read {
            seq: self.seq,
            ask: ask.clone(),
            rich: true,
            prefetch: false,
        });
        self.asked = Some(ask);
        // A new question about a new file: whatever was read ahead was read
        // around the old one.
        self.prefetched = None;
    }

    /// Read a neighbor's facts into the cache, so arriving there is free.
    /// Nothing comes back — the answer is for the file's *next* visit.
    fn prefetch(&mut self, path: &Path, rich: bool) {
        let _ = self.tx.send(MetaJob::Read {
            seq: self.seq,
            ask: MetaAsk {
                path: path.to_path_buf(),
                kind: None,
                dimensions: None,
                format: None,
                profile: None,
            },
            rich,
            prefetch: true,
        });
    }

    /// Have `around`'s neighbors been read ahead, at this depth?
    fn has_prefetched(&self, around: &Path, rich: bool) -> bool {
        self.prefetched
            .as_ref()
            .is_some_and(|(p, r)| p == around && *r >= rich)
    }

    fn mark_prefetched(&mut self, around: &Path, rich: bool) {
        self.prefetched = Some((around.to_path_buf(), rich));
    }

    /// The newest answer that is not older than one already taken.
    pub(super) fn poll(&mut self) -> Option<Meta> {
        let mut out = None;
        for (seq, meta) in self.rx.try_iter() {
            if seq >= self.landed {
                self.landed = seq;
                out = Some(meta);
            }
        }
        out
    }

    /// Is there already a question outstanding about this file — of *any*
    /// shape?
    ///
    /// The bar can ask before the document has landed, and it can only ask the
    /// bare question (no kind, no dimensions); the document's own ask carries
    /// both. Two asks means two answers, and the bare one arriving second
    /// would quietly take the dimensions back off a bar that had them. So the
    /// bar asks only when nothing at all has been asked for this file.
    fn asks_about(&self, path: &Path) -> bool {
        self.asked.as_ref().is_some_and(|a| a.path == path)
    }

    /// A navigation: the outstanding question was about a file nobody is
    /// looking at any more, so the next draw is free to ask again.
    pub(super) fn forget(&mut self) {
        self.asked = None;
        self.prefetched = None;
    }

    /// The file changed on disk, or stopped being this file at all. The
    /// timestamp in the cache key catches an overwrite on its own; this is for
    /// the cases where the *name* moved — a rename, a trash, a chooser pointing
    /// back at something this session has already read.
    fn invalidate(&mut self, path: &Path) {
        let _ = self.tx.send(MetaJob::Forget(path.to_path_buf()));
        if self.asked.as_ref().is_some_and(|a| a.path == path) {
            self.asked = None;
        }
        self.prefetched = None;
    }

    /// The app answered this one itself. A model's facts are the app's — it is
    /// holding the parsed mesh — so its `Meta` is built on the spot and this
    /// says so: nothing already in flight may land on top of it, and the draw
    /// must not ask for the same file again.
    pub(super) fn take_over(&mut self, ask: MetaAsk) {
        self.landed = self.seq + 1;
        self.asked = Some(ask);
    }
}

impl App {
    pub(super) fn ensure_meta_reader(&mut self) {
        if self.meta_reader.is_some() {
            return;
        }
        let waker = self.library.waker_handle();
        self.meta_reader = Some(MetaReader::new(std::sync::Arc::new(move || {
            if let Some(w) = waker.get() {
                w();
            }
        })));
    }

    /// Ask the worker for `path`'s facts. Idempotent: asking for the same
    /// things again is what the draw does every frame, and costs a comparison.
    ///
    /// `format` is the codec label for a container no sniffer can name, which
    /// only the caller holding the probe's answer has — see [`MetaAsk::format`].
    pub(super) fn request_meta(
        &mut self,
        path: &Path,
        kind: Option<DocKind>,
        dimensions: Option<(u32, u32)>,
        format: Option<String>,
    ) {
        self.ensure_meta_reader();
        if let Some(reader) = &mut self.meta_reader {
            reader.request(MetaAsk {
                path: path.to_path_buf(),
                kind,
                dimensions,
                format,
                profile: None,
            });
        }
    }

    /// The document's own ask for a decoded still: its kind, its display
    /// size, and the color profile its pixels were converted from.
    pub(super) fn request_still_meta(&mut self, path: &Path, frame: &crate::state::Frame) {
        self.ensure_meta_reader();
        if let Some(reader) = &mut self.meta_reader {
            reader.request(MetaAsk {
                path: path.to_path_buf(),
                kind: Some(frame.kind),
                dimensions: Some(frame.display_size()),
                format: None,
                profile: frame.profile.clone(),
            });
        }
    }

    /// The bare ask, on the frame the file appears — **before** anything has
    /// been decoded.
    ///
    /// This is what killed the blank strip. The bar used to be asked for from
    /// the *draw*, and only when it was up; now every navigation asks at once,
    /// the cheap half comes back in microseconds, and the name, the format, the
    /// size and the dates are on screen with the first frame of the crossfade.
    /// The document's own ask follows when it lands and adds the dimensions —
    /// and finds the expensive half already in the worker's cache, so it costs
    /// a `stat` rather than a second EXIF parse.
    ///
    /// Once that has landed and the worker is idle, the neighbors are read
    /// ahead: always the cheap half, and the expensive one only with the info
    /// bar up, since that is the only state in which anything is about to print
    /// a camera and a lens.
    ///
    /// **Asking earlier was not enough** (2026-08-10). An ask is still a round
    /// trip — send, worker, wake, poll — so the frame the arrow key landed on had
    /// no `Meta` whatever the worker already knew, and the bar was not drawn on
    /// it: one blank strip per navigation, hit or miss. So the read-ahead cache
    /// is looked in *here*, on this thread, before the ask; and since both
    /// neighbors are read ahead, arrowing through a folder never asks at all.
    pub(super) fn tick_meta(&mut self) {
        if !self.has_file() {
            return;
        }
        let path = self.path();
        let asking = self
            .meta_reader
            .as_ref()
            .is_some_and(|r| r.asks_about(&path));
        // **The hit, in this frame.** `tick_meta` runs before anything draws, so
        // facts the worker has already read are installed in time to be drawn on
        // the navigation frame itself rather than one wake-up later — which is
        // the frame the bar used to be missing from (`MetaReader::cached`).
        if self.meta.is_none() {
            let ask = MetaAsk {
                path: path.clone(),
                kind: None,
                dimensions: None,
                format: None,
                profile: None,
            };
            self.meta = self.meta_reader.as_ref().and_then(|r| r.cached(&ask));
        }
        // Asked for whenever the expensive half is still missing — a neighbor
        // read ahead with the bar down is a cheap-only hit, and the EXIF the
        // panel wants is still owed. `asking` is what keeps the bare ask from
        // racing the document's own (see `asks_about`).
        if !self.meta.as_ref().is_some_and(|m| m.rich) && !asking {
            self.request_meta(&path, None, None, None);
            return;
        }
        // Idle means the file on screen has both halves. Reading ahead while
        // the current file's own EXIF is still outstanding would put a
        // neighbor's read in front of the one somebody is looking at.
        if !self.meta.as_ref().is_some_and(|m| m.rich) {
            return;
        }
        let rich = self.info_open || self.details_open;
        if self
            .meta_reader
            .as_ref()
            .is_some_and(|r| r.has_prefetched(&path, rich))
        {
            return;
        }
        let neighbors: Vec<PathBuf> = [1isize, -1]
            .iter()
            .filter_map(|&o| self.siblings.peek(o).map(Path::to_path_buf))
            .filter(|p| *p != path)
            .collect();
        if let Some(reader) = &mut self.meta_reader {
            for neighbor in &neighbors {
                reader.prefetch(neighbor, rich);
            }
            reader.mark_prefetched(&path, rich);
        }
    }

    /// The file at `path` is not what the worker last read there — renamed,
    /// saved over, or thrown away.
    pub(super) fn forget_meta(&mut self, path: &Path) {
        if let Some(reader) = &mut self.meta_reader {
            reader.invalidate(path);
        }
    }

    /// Is the info bar on screen right now?
    ///
    /// `info_open` is the *switch* and this is the *sight of it*: edit mode
    /// puts the toolbar where the bar goes, so the bar is hidden for as long
    /// as that lasts and comes back on its own afterwards. The same is true of
    /// the rename field and the help sheet, both of which are modal and would
    /// be reading a caption over a dialog.
    pub(super) fn info_bar_visible(&self) -> bool {
        self.info_open && !self.edit_mode && !self.help.open && self.rename.is_none()
    }

    /// …and the expanded panel, on the same terms and for the same reasons: a
    /// table of camera settings over a modal dialog is a caption on the wrong
    /// thing, and edit mode is about the marks.
    pub(super) fn details_visible(&self) -> bool {
        self.details_open && !self.edit_mode && !self.help.open && self.rename.is_none()
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::time::Duration;

    /// **Arrowing back is free** (2026-08-10). The worker keeps the expensive
    /// half of what it has read, keyed by the file *and its timestamp*, so the
    /// most likely navigation there is — one file forward and one back — does
    /// not pay for the same EXIF twice. A rewrite moves the timestamp and the
    /// entry is dropped without anybody having to say so.
    #[test]
    fn the_meta_cache_holds_a_file_until_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([1, 2, 3, 255]))
            .save(&a)
            .unwrap();
        image::RgbaImage::from_pixel(2, 4, image::Rgba([4, 5, 6, 255]))
            .save(&b)
            .unwrap();

        let mut cache = MetaCache::default();
        // What the worker does with one job, in order: stat, look, read what is
        // not there. The read is deliberately *outside* the lookup (the UI thread
        // holds this cache's lock inside a frame), so the test spells it out too.
        let read = |cache: &mut MetaCache, path: &Path| -> Held {
            let stamp = stamp_of(path);
            if let Some(held) = cache.held(path, stamp) {
                return held;
            }
            let cheap = Meta::read_cheap(path);
            cache.put(path, stamp, cheap.clone());
            (cheap, None)
        };

        let (cheap, rich) = read(&mut cache, &a);
        assert_eq!(cheap.format, "PNG");
        assert!(rich.is_none(), "nothing rich asked yet");
        cache.put_rich(&a, stamp_of(&a), RichMeta::default());

        // Away and back: the same entry, expensive half and all.
        read(&mut cache, &b);
        let (_, rich) = read(&mut cache, &a);
        assert!(rich.is_some(), "the EXIF was read a second time");
        // …and the youngest is at the back, which is what the eviction order is.
        assert_eq!(cache.entries.last().unwrap().path, a);
        assert_eq!(cache.entries.len(), 2);

        // Rewritten: a new timestamp is a new file as far as this is concerned.
        std::thread::sleep(Duration::from_millis(20));
        image::RgbaImage::from_pixel(8, 8, image::Rgba([9, 9, 9, 255]))
            .save(&a)
            .unwrap();
        let (_, rich) = read(&mut cache, &a);
        assert!(rich.is_none(), "a stale answer survived");
        assert_eq!(cache.entries.len(), 2, "and the stale copy did not linger");

        // Told outright — a rename, a trash, an overwrite the clock missed.
        cache.forget(&a);
        assert!(!cache.entries.iter().any(|e| e.path == a));

        // The cap holds, oldest out first.
        for i in 0..META_CACHE + 4 {
            let path = dir.path().join(format!("f{i}.png"));
            std::fs::write(&path, b"not a png").unwrap();
            read(&mut cache, &path);
        }
        assert_eq!(cache.entries.len(), META_CACHE);
        assert!(
            cache.entries.last().unwrap().path.ends_with("f11.png"),
            "the newest is the one that stayed"
        );
    }

    /// **The hit the UI thread can take inside a frame** (2026-08-10) — the
    /// second half of killing the info bar's flash.
    ///
    /// Asking on the navigation rather than on the draw was not enough: the ask
    /// still went to a worker and came back on the *next* wake-up, so a hit and a
    /// miss cost the same one blank frame. This lookup is by **name alone**,
    /// because the timestamp is a `stat` and there is a frame being drawn — a
    /// file that changed under the app is one frame stale here and corrected by
    /// the ask that is running in parallel.
    #[test]
    fn the_ui_thread_reads_the_meta_cache_by_name_alone() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.png");
        image::RgbaImage::from_pixel(4, 2, image::Rgba([1, 2, 3, 255]))
            .save(&a)
            .unwrap();

        let mut cache = MetaCache::default();
        assert!(
            cache.any(&a).is_none(),
            "nothing read, nothing to hand over"
        );

        let stamp = stamp_of(&a);
        cache.put(&a, stamp, Meta::read_cheap(&a));
        let (cheap, rich) = cache.any(&a).expect("the cheap half is enough to draw");
        assert_eq!(cheap.format, "PNG");
        assert!(rich.is_none(), "a cheap-only entry still owes its EXIF");

        // The expensive half joins it, and the peek hands over both — which is
        // what makes a `Shift+I` panel land whole on an arrow key back.
        cache.put_rich(&a, stamp, RichMeta::default());
        assert!(cache.any(&a).expect("held").1.is_some());

        // Rewritten under the app: no `stat` here, so this is deliberately the
        // answer from a moment ago rather than no answer at all.
        std::thread::sleep(Duration::from_millis(20));
        image::RgbaImage::from_pixel(8, 8, image::Rgba([9, 9, 9, 255]))
            .save(&a)
            .unwrap();
        assert!(
            cache.any(&a).is_some(),
            "a stale fact beats a bar that is not drawn"
        );
        // …and the worker's own lookup, which does stat, is what corrects it.
        assert!(cache.held(&a, stamp_of(&a)).is_none());

        cache.forget(&a);
        assert!(cache.any(&a).is_none());
    }
}
