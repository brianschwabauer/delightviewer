//! The grade panel's histogram: what the still would write, counted, and drawn
//! over the top of the panel's list (`gradepanel::TOP`).
//!
//! **Counted off the event loop.** `dlv_doc::grade::histogram` runs the whole
//! still pipeline over a proxy of the picture 512 pixels across — the front
//! end, the body, the mixer, pop and the vignette — which is tens of
//! milliseconds on a big RAW, and a slider being dragged asks for a new one
//! every frame. So it runs on a thread of its own behind a one-place mailbox
//! ([`Latest`]): a request made while one is being counted *replaces* whatever
//! was waiting rather than queueing behind it, so at most one count is ever
//! waiting and the one that runs next is always the newest. The panel shows
//! the last answer until the next one lands.
//!
//! **Drawn additively.** Red, green and blue are each a column of their own
//! color, and where two overlap the column is their sum — yellow, cyan,
//! magenta, and gray where all three do — so the three are one picture rather
//! than three translucent sheets fighting for the top. Luma is a line over
//! them. The corners carry the clipping marks: the top left lights when more
//! than [`CLIP_SHOWN`] of the picture is crushed to black, the top right when
//! as much is blown to white.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};

use dlv_doc::edit::Rect as DocRect;
use dlv_doc::grade::{Finish, GradeParams, Histogram};
use dlv_doc::Orientation;
use egui::{Color32, Mesh, Painter, Pos2, Rect, Shape, Stroke};

use crate::state::{Frame, Waker};

use super::{TEXT, TEXT_DIM};

/// How many source pixels the proxy is across its long edge.
pub const MAX_SIDE: u32 = 512;
/// The share of the picture that has to clip before a corner lights: one
/// pixel in two thousand. Fewer is a specular glint, which is meant to clip.
pub const CLIP_SHOWN: f32 = 0.0005;

/// The well the graph sits in: a step under the panel's ground.
const WELL: Color32 = Color32::from_rgb(12, 12, 17);
/// Each channel's contribution where it is the only one there. Blue is a
/// touch stronger because the eye reads pure blue as darker than the others.
const RED: [f32; 3] = [150.0, 26.0, 26.0];
const GREEN: [f32; 3] = [22.0, 132.0, 30.0];
const BLUE: [f32; 3] = [30.0, 46.0, 170.0];
/// The clipping marks, lit: the shadows' cold and the highlights' hot.
const LOW_LIT: Color32 = Color32::from_rgb(96, 156, 255);
const HIGH_LIT: Color32 = Color32::from_rgb(255, 104, 92);
/// How far the graph sits inside its well, and the size of a corner mark.
const GRAPH_INSET: f32 = 6.0;
const MARK: f32 = 9.0;

// ── The mailbox ────────────────────────────────────────────────────────────

/// A one-place mailbox: [`Latest::put`] replaces what is waiting, so nothing
/// ever queues behind it. The pure half of the worker, and what its tests are
/// written against.
#[derive(Debug)]
pub struct Latest<T> {
    waiting: Option<T>,
}

impl<T> Default for Latest<T> {
    fn default() -> Latest<T> {
        Latest { waiting: None }
    }
}

impl<T> Latest<T> {
    /// Leave `value`, superseding anything not yet taken. Returns whether a
    /// waiting value was dropped for it.
    pub fn put(&mut self, value: T) -> bool {
        self.waiting.replace(value).is_some()
    }

    pub fn take(&mut self) -> Option<T> {
        self.waiting.take()
    }
}

/// What a count is of — everything that changes the answer. The frame is
/// compared by identity: a RAW that has just been developed is a new frame
/// at the same path.
#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    pub path: PathBuf,
    pub frame: usize,
    pub grade: GradeParams,
    pub finish: Finish,
    pub crop: Option<DocRect>,
    pub orient: Orientation,
    /// The straighten and the keystones, which turn and warp the crop in the
    /// source the count walks.
    pub geometry: dlv_doc::edit::Geometry,
}

pub struct Request {
    pub key: Key,
    pub frame: Arc<Frame>,
}

/// Which keys are already accounted for: the one being counted or waiting to
/// be, and the one on screen. A frame asks every time; only a key that is
/// neither is worth a count.
#[derive(Debug, Default)]
pub struct Asked {
    pending: Option<Key>,
    shown: Option<Key>,
}

impl Asked {
    pub fn wants(&self, key: &Key) -> bool {
        self.pending.as_ref() != Some(key) && self.shown.as_ref() != Some(key)
    }

    pub fn asked(&mut self, key: Key) {
        self.pending = Some(key);
    }

    /// A count landed for `key`. It is shown whether or not it is the newest
    /// — the last answer stays up until the next one — and it closes the
    /// question only if it was the question still open.
    pub fn landed(&mut self, key: Key) {
        if self.pending.as_ref() == Some(&key) {
            self.pending = None;
        }
        self.shown = Some(key);
    }

    /// The count for `key` panicked. The question is closed all the same,
    /// so the next change asks again — and `key` itself is not asked for
    /// again, which would only panic again, once a frame. What is on screen
    /// stays.
    pub fn failed(&mut self, key: Key) {
        self.landed(key);
    }
}

// ── The worker ─────────────────────────────────────────────────────────────

type Mailbox = Arc<(Mutex<Latest<Request>>, Condvar)>;
/// What comes back: each count, or `None` for one that panicked.
type Answers = Receiver<(Key, Option<Histogram>)>;

/// The histogram's thread, started by the first request.
#[derive(Default)]
pub struct Worker {
    running: Option<(Mailbox, Answers)>,
    asked: Asked,
    /// The last count that landed, and what it was of.
    pub latest: Option<(Key, Arc<Histogram>)>,
}

impl Worker {
    /// Ask for `key`, unless it is already being counted or already shown.
    /// `waker` rings the event loop's doorbell when a count lands; it is only
    /// asked for when the thread starts.
    pub fn request(&mut self, key: Key, frame: &Arc<Frame>, waker: impl FnOnce() -> Waker) {
        if !self.asked.wants(&key) {
            return;
        }
        let (mailbox, _) = self.running.get_or_insert_with(|| spawn(waker()));
        let (lock, ready) = &**mailbox;
        lock.lock().unwrap_or_else(|e| e.into_inner()).put(Request {
            key: key.clone(),
            frame: frame.clone(),
        });
        ready.notify_one();
        self.asked.asked(key);
    }

    /// Take whatever has landed. True when the panel has something new to
    /// draw.
    pub fn poll(&mut self) -> bool {
        let Some((_, rx)) = &self.running else {
            return false;
        };
        // Every answer, not only the last: a failed count after a good one
        // must still close its own question, and the good one is still the
        // newest picture there is.
        let mut drawn = false;
        for (key, hist) in rx.try_iter() {
            match hist {
                Some(hist) => {
                    self.asked.landed(key.clone());
                    self.latest = Some((key, Arc::new(hist)));
                    drawn = true;
                }
                None => self.asked.failed(key),
            }
        }
        drawn
    }

    pub fn histogram(&self) -> Option<Arc<Histogram>> {
        self.latest.as_ref().map(|(_, h)| h.clone())
    }

    /// Is a count asked for and not yet back?
    #[cfg(test)]
    pub fn busy(&self) -> bool {
        self.asked.pending.is_some()
    }
}

fn spawn(waker: Waker) -> (Mailbox, Answers) {
    let mailbox: Mailbox = Arc::new((Mutex::new(Latest::default()), Condvar::new()));
    let (tx, rx) = mpsc::channel();
    let inbox = mailbox.clone();
    std::thread::spawn(move || loop {
        let job = {
            let (lock, ready) = &*inbox;
            let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = slot.take() {
                    break job;
                }
                slot = ready.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
        };
        let Request { key, frame } = job;
        // A count that panics is that count's failure, not the thread's: a
        // dead thread would leave the question open for good and the graph
        // frozen on its last answer for the rest of the session.
        let hist =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| count(&key, &frame))).ok();
        if tx.send((key, hist)).is_err() {
            return;
        }
        waker();
    });
    (mailbox, rx)
}

/// The count itself: the still pipeline over a proxy of `frame`, as `key`
/// grades it.
fn count(key: &Key, frame: &Frame) -> Histogram {
    let vignette = dlv_doc::grade::Frame::corrected(
        frame.width,
        frame.height,
        frame.orientation.then(key.orient),
        key.crop,
        key.geometry,
    );
    dlv_doc::grade::histogram(
        frame.source(),
        frame.width,
        frame.height,
        (&key.grade, &key.finish),
        &vignette,
        MAX_SIDE,
    )
}

// ── Drawing ────────────────────────────────────────────────────────────────

/// The heights of one bin's three columns, 0–1, against the tallest bin that
/// is not at either end: the ends are where clipping piles up, and scaling
/// to a spike there would flatten everything else into the floor.
fn heights(h: &Histogram) -> Vec<[f32; 3]> {
    let peak = (1..255)
        .map(|i| h.red[i].max(h.green[i]).max(h.blue[i]))
        .max()
        .unwrap_or(0)
        .max(1) as f32;
    (0..256)
        .map(|i| [h.red[i], h.green[i], h.blue[i]].map(|v| (v as f32 / peak).min(1.0)))
        .collect()
}

/// The color of a stretch of column where the channels in `on` overlap:
/// the well plus each of their contributions.
fn additive(on: &[usize]) -> Color32 {
    let mut c = [WELL.r() as f32, WELL.g() as f32, WELL.b() as f32];
    for &ch in on {
        let add = [RED, GREEN, BLUE][ch];
        for k in 0..3 {
            c[k] += add[k];
        }
    }
    Color32::from_rgb(
        c[0].min(255.0) as u8,
        c[1].min(255.0) as u8,
        c[2].min(255.0) as u8,
    )
}

/// One bin's column as stretches from the floor up: `(from, to, color)`,
/// each stretch the sum of the channels that reach past it.
pub fn stretches(h: [f32; 3]) -> Vec<(f32, f32, Color32)> {
    let mut order = [0usize, 1, 2];
    order.sort_by(|a, b| h[*a].total_cmp(&h[*b]));
    let mut out = Vec::new();
    let mut from = 0.0;
    for (j, &ch) in order.iter().enumerate() {
        let to = h[ch];
        if to > from {
            out.push((from, to, additive(&order[j..])));
            from = to;
        }
    }
    out
}

/// Is `share` of the picture enough clipping to light a corner?
pub fn lit(share: f32) -> bool {
    share > CLIP_SHOWN
}

/// The histogram's well, graph and corner marks at `rect`. `radius` is the
/// well's corners; `clipping` is whether the picture is showing its clipping
/// warnings, which outlines the marks; `hover` warms the well.
pub fn paint(
    painter: &Painter,
    rect: Rect,
    radius: f32,
    hist: Option<&Histogram>,
    clipping: bool,
    hover: f32,
) {
    let well = WELL.lerp_to_gamma(Color32::from_rgb(22, 22, 28), 0.6 * hover);
    painter.rect_filled(rect, radius, well);
    let graph = rect.shrink(GRAPH_INSET);
    if let Some(h) = hist.filter(|h| h.samples > 0) {
        let cols = heights(h);
        let w = graph.width() / 256.0;
        let mut mesh = Mesh::default();
        for (i, col) in cols.iter().enumerate() {
            let x0 = graph.min.x + i as f32 * w;
            let x1 = x0 + w;
            for (from, to, c) in stretches(*col) {
                let y0 = graph.max.y - from * graph.height();
                let y1 = graph.max.y - to * graph.height();
                mesh.add_colored_rect(Rect::from_min_max(Pos2::new(x0, y1), Pos2::new(x1, y0)), c);
            }
        }
        painter.add(Shape::mesh(mesh));
        let lpeak = (1..255).map(|i| h.luma[i]).max().unwrap_or(0).max(1) as f32;
        let line: Vec<Pos2> = (0..256)
            .map(|i| {
                let v = (h.luma[i] as f32 / lpeak).min(1.0);
                Pos2::new(
                    graph.min.x + (i as f32 + 0.5) * w,
                    graph.max.y - v * graph.height(),
                )
            })
            .collect();
        painter.add(Shape::line(
            line,
            Stroke::new(1.0, TEXT.gamma_multiply(0.55)),
        ));
    }
    let (low, high) = hist.map_or((false, false), |h| {
        (lit(h.clipped_low), lit(h.clipped_high))
    });
    let tl = rect.min + egui::vec2(GRAPH_INSET, GRAPH_INSET);
    let tr = Pos2::new(rect.max.x - GRAPH_INSET, rect.min.y + GRAPH_INSET);
    corner(
        painter,
        [tl, tl + egui::vec2(MARK, 0.0), tl + egui::vec2(0.0, MARK)],
        low,
        LOW_LIT,
        clipping,
    );
    corner(
        painter,
        [tr, tr + egui::vec2(0.0, MARK), tr - egui::vec2(MARK, 0.0)],
        high,
        HIGH_LIT,
        clipping,
    );
}

/// The corner marks' targets in a well at `rect` — shadows', then
/// highlights' — each a full 36 pt square in its corner, for a tip.
pub fn corner_targets(rect: Rect) -> [Rect; 2] {
    let size = egui::vec2(36.0, 36.0).min(rect.size());
    [
        Rect::from_min_size(rect.min, size),
        Rect::from_min_size(Pos2::new(rect.max.x - size.x, rect.min.y), size),
    ]
}

/// What a corner's tip says: how much of the picture clips there.
pub fn corner_label(hist: Option<&Histogram>, high: bool) -> String {
    let (share, to) = match high {
        true => (hist.map(|h| h.clipped_high), "white"),
        false => (hist.map(|h| h.clipped_low), "black"),
    };
    match share {
        Some(s) if s > 0.0 && s < 0.001 => format!("under 0.1% clipped to {to}"),
        Some(s) => format!("{:.1}% clipped to {to}", s * 100.0),
        None => format!("clipping to {to}"),
    }
}

/// One corner mark: dim when nothing clips there, lit when something does,
/// and outlined while the picture shows its warnings.
fn corner(painter: &Painter, pts: [Pos2; 3], on: bool, lit: Color32, clipping: bool) {
    let fill = if on {
        lit
    } else {
        TEXT_DIM.gamma_multiply(0.35)
    };
    let stroke = if clipping {
        Stroke::new(1.25, TEXT)
    } else {
        Stroke::NONE
    };
    painter.add(Shape::convex_polygon(pts.to_vec(), fill, stroke));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(exposure: f64) -> Key {
        Key {
            path: PathBuf::from("/tmp/a.jpg"),
            frame: 1,
            grade: GradeParams {
                exposure,
                ..GradeParams::default()
            },
            finish: Finish::default(),
            crop: None,
            orient: Orientation::Normal,
            geometry: Default::default(),
        }
    }

    /// The newest request wins and nothing queues behind it.
    #[test]
    fn the_mailbox_holds_only_the_latest() {
        let mut m = Latest::default();
        assert!(!m.put(1));
        assert!(m.put(2), "the first was superseded");
        assert!(m.put(3));
        assert_eq!(m.take(), Some(3));
        assert_eq!(m.take(), None, "nothing was queued behind it");
    }

    /// A key being counted, or already on screen, is not asked for again; a
    /// stale answer still shows, and leaves the newer question open.
    #[test]
    fn requests_are_coalesced() {
        let mut a = Asked::default();
        assert!(a.wants(&key(0.0)));
        a.asked(key(0.0));
        assert!(!a.wants(&key(0.0)), "already being counted");
        assert!(a.wants(&key(0.5)));
        a.asked(key(0.5));
        // The first count lands after the second was asked for.
        a.landed(key(0.0));
        assert!(!a.wants(&key(0.5)), "still open");
        assert!(!a.wants(&key(0.0)), "on screen");
        a.landed(key(0.5));
        assert!(!a.wants(&key(0.5)));
        assert!(a.wants(&key(0.0)), "going back is a new question");
        let mut moved = key(0.5);
        moved.crop = Some(DocRect::from_size(10.0, 10.0));
        assert!(a.wants(&moved), "a crop is part of the question");
        let mut turned = key(0.5);
        turned.geometry.degrees = 2.5;
        assert!(a.wants(&turned), "so is the straighten");
        let mut keyed = key(0.5);
        keyed.geometry.vertical = 12.0;
        assert!(a.wants(&keyed), "and a keystone");
    }

    /// A count that panics closes its own question and leaves the thread
    /// alive — the key that panicked is not asked for again, and the next
    /// one is counted and drawn.
    #[test]
    fn a_count_that_panics_does_not_freeze_the_graph() {
        let frame = |w: u32, h: u32, raw: Option<dlv_doc::rawdev::RawImage>| {
            Arc::new(Frame {
                width: w,
                height: h,
                rgba: vec![128; (w * h * 4) as usize],
                orientation: Orientation::Normal,
                kind: dlv_doc::DocKind::Still,
                raw: raw.map(Arc::new),
                profile: None,
            })
        };
        // A RAW that says it is 64 × 64 and holds one sample: the count
        // reads past the end of it.
        let short = dlv_doc::rawdev::RawImage {
            width: 64,
            height: 64,
            cam: vec![0; 4],
            wb_as_shot: [2.0, 1.0, 1.5],
            cam_to_srgb: [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]],
            orientation: Orientation::Normal,
            model: String::new(),
            iso: 100,
            clip: [1.0; 3],
            noise: [0.0; 2],
            xyz_to_cam: [10000, 0, 0, 0, 10000, 0, 0, 0, 10000],
        };
        let wait = |w: &mut Worker, done: &dyn Fn(&Worker) -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !done(w) && std::time::Instant::now() < deadline {
                w.poll();
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
        };
        let mut w = Worker::default();
        w.request(key(0.0), &frame(64, 64, Some(short)), || Arc::new(|| {}));
        wait(&mut w, &|w| w.asked.pending.is_none());
        assert!(w.asked.pending.is_none(), "the question was closed");
        assert!(w.latest.is_none(), "and nothing was drawn for it");
        assert!(!w.asked.wants(&key(0.0)), "nor is it asked again");
        w.request(key(0.5), &frame(8, 8, None), || Arc::new(|| {}));
        wait(&mut w, &|w| w.latest.is_some());
        assert_eq!(w.latest.as_ref().map(|(k, _)| k.clone()), Some(key(0.5)));
        assert!(w.histogram().is_some_and(|h| h.samples > 0));
    }

    /// Where the channels overlap the column is their sum: all three are
    /// gray, two are the secondary, one is itself.
    #[test]
    fn the_channels_add() {
        let s = stretches([0.5, 0.8, 0.2]);
        assert_eq!(s.len(), 3);
        assert_eq!((s[0].0, s[0].1), (0.0, 0.2));
        assert_eq!(s[0].2, additive(&[0, 1, 2]));
        assert_eq!((s[1].0, s[1].1), (0.2, 0.5));
        assert_eq!(s[1].2, additive(&[0, 1]), "red and green: yellow");
        assert_eq!((s[2].0, s[2].1), (0.5, 0.8));
        assert_eq!(s[2].2, additive(&[1]));
        let gray = additive(&[0, 1, 2]);
        assert!(gray.r() > 150 && gray.g() > 150 && gray.b() > 150);
        assert!(stretches([0.0; 3]).is_empty());
        assert_eq!(
            stretches([0.4; 3]).len(),
            1,
            "equal heights are one stretch"
        );
        assert!(lit(0.001) && !lit(0.0004));
    }
}
