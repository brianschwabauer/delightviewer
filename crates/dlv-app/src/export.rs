//! Save and export jobs (§4.5, §6 M4): the worker that turns an [`EditDoc`]
//! and a decoded still into a file, and the toast that reports it.
//!
//! A save is a full-resolution bake plus an encode — tens of milliseconds for
//! a PNG, and **seconds** for an avif, because libaom at `-still-picture` is
//! not fast. None of that may happen on the event loop, so it happens here, on
//! one worker thread, in request order, with the same doorbell every other
//! worker rings (`state.rs`'s `Waker`).
//!
//! The pixels are handed over as the library's own `Arc<Frame>` — not a copy;
//! a 4000×3000 still is 48 MB — and the job owns a *clone* of the document, so
//! editing on while a save runs cannot change what is being written.
//!
//! M5 gave the same worker a second kind of job. A video save is minutes, not
//! milliseconds, so [`Done`] grew a `Progress` variant (M4's handoff note
//! asked for exactly that rather than a second worker) and the toast counts up
//! while it runs. Video jobs carry a clone of the app's `Device`/`Queue`,
//! because the frame walk renders through the preview's own shader — see
//! `videoexport.rs`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use dlv_doc::animsave::{self, AnimFormat};
use dlv_doc::edit::EditDoc;
use dlv_doc::save::{self, Format};
use dlv_doc::Animation;

use crate::state::{Frame, Waker};

/// One save: a baked still, a baked animation, or a re-encoded/stream-copied
/// clip.
pub enum Job {
    Still(StillJob),
    /// An animated still (§6 M6): the same bake, once per frame, re-encoded to
    /// the source's own animated format.
    Animated(Box<AnimJob>),
    Video(Box<VideoJob>),
    /// A PDF (§6 M7): the marks written into the pages' own content streams
    /// and the document saved as a copy. The only job here that carries **no
    /// pixels at all** — the source is re-opened on this thread and edited in
    /// place, because pdfium's handles cannot cross one (`dlv_doc::pdfsave`).
    Pdf(PdfJob),
    /// A PDF's pages, as pictures (§6 M9's Image tab). Like [`PdfJob`] it
    /// carries a path rather than pixels; unlike it, it writes **many** files
    /// and counts them out loud.
    PdfImages(Box<PdfImagesJob>),
    /// An SVG (§6 M12): the marks spliced into the drawing's own text as one
    /// group. Carries a path rather than pixels for [`PdfJob`]'s reason turned
    /// around — the thing being written *is* the source file, and the app is
    /// holding a parsed tree rather than the bytes.
    Svg(SvgJob),
    /// A drawing as a picture (§6 M12's Image tab): rendered at a multiple of
    /// its own size, with the marks baked into the pixels.
    SvgImage(Box<SvgImageJob>),
    /// One frame of a clip, as a still (`Alt`+`s`). The decode is the only
    /// part that is not [`StillJob`]'s: the frame has to be pulled out of the
    /// file before there are any pixels to bake, and that is seconds of
    /// seeking on a long source — squarely worker work.
    VideoFrame(Box<VideoFrameJob>),
    /// A model's turntable (§6 M14): a hundred-odd offscreen renders piped
    /// into ffmpeg. It carries the *scene* rather than pixels — the frames do
    /// not exist yet — and the app's device, because they are made on the GPU.
    Turntable(Box<TurntableJob>),
    /// Paper (`Ctrl`+`p`): the bake, render or PDF write one of the jobs above
    /// would do, into a temp file, and that file handed to `lp`. On this
    /// worker for the same reason they are — a bake is a bake whoever asked
    /// for it — and in the same queue, so a print asked for straight after a
    /// save prints what the save wrote rather than racing it.
    ///
    /// It is the one job that leaves **nothing behind**: `lp` copies the file
    /// into the spool before it exits and the temp file goes straight after.
    /// So there is no destination to reserve a name for and nothing to fold
    /// back into the folder's index.
    Print(Box<PrintJob>),
}

impl Job {
    fn dest(&self) -> &Path {
        match self {
            Job::Still(j) => &j.dest,
            Job::Animated(j) => &j.dest,
            Job::Video(j) => &j.plan.dest,
            Job::VideoFrame(j) => &j.dest,
            Job::Turntable(j) => &j.plan.dest,
            Job::Pdf(j) => &j.dest,
            Job::Svg(j) => &j.dest,
            Job::SvgImage(j) => &j.dest,
            // The set's first member, which is what the toast names — one
            // file's name is a poor description of forty, and the message says
            // how many there were beside it.
            Job::PdfImages(j) => j.dests.first().map(|p| p.as_path()).unwrap_or(&j.src),
            // A print has no destination on disk. What stands in for one is
            // the name the toast and the log call it by — the source's.
            Job::Print(j) => Path::new(&j.display_name),
        }
    }

    /// **Every** file this job will write, which is what it reserved and what
    /// it gives back when it ends. One for all of them except a page set,
    /// which is the whole reason this is not `dest()`.
    fn dests(&self) -> Vec<PathBuf> {
        match self {
            Job::PdfImages(j) => j.dests.clone(),
            // Nothing written, so nothing claimed and nothing to index.
            Job::Print(_) => Vec::new(),
            other => vec![other.dest().to_path_buf()],
        }
    }

    fn overwrite(&self) -> bool {
        match self {
            Job::Still(j) => j.overwrite,
            Job::Animated(j) => j.overwrite,
            Job::Video(j) => j.overwrite,
            Job::Pdf(j) => j.overwrite,
            Job::Svg(j) => j.overwrite,
            // A picture of a drawing is never an overwrite of the drawing it
            // came out of: they are different kinds of file.
            Job::SvgImage(_) => false,
            // A picture of a page is never an overwrite of the document it came
            // out of: they are different kinds of file.
            Job::PdfImages(_) => false,
            // Always a new file: the frame is not the clip, so there is
            // nothing it could sensibly overwrite.
            Job::VideoFrame(_) => false,
            // Nor is a turn of a model the model it turns.
            Job::Turntable(_) => false,
            // A print writes no file at all.
            Job::Print(_) => false,
        }
    }
}

/// One print: what goes on the paper, and the `lp` call that puts it there.
pub struct PrintJob {
    pub source: PrintSource,
    pub request: crate::cups::LpRequest,
    /// The source file's name — what the toast says was sent, and the stem
    /// the temp file is named after.
    pub display_name: String,
}

/// What a print bakes before `lp` sees it. Each variant is the matching save
/// job's own fields, less the two a print decides for itself: the destination
/// (a temp file) and the format (PNG, for anything that is pixels — lossless,
/// and every CUPS image filter reads it).
pub enum PrintSource {
    /// A baked still — a photograph, or the frame an animation is on. The
    /// pixels and document a [`StillJob`] would carry.
    Still { frame: Arc<Frame>, edit: EditDoc },
    /// A PDF. **An untouched one is handed to `lp` as itself** — it is already
    /// exactly what would come out of a save. One with marks, fills or a crop
    /// is written to a temp copy first, exactly as a [`PdfJob`] writes a save.
    /// `password` opens a protected one, which is never edited.
    Pdf {
        src: PathBuf,
        edit: EditDoc,
        password: Option<String>,
    },
    /// A drawing, rendered the way an [`SvgImageJob`] renders one.
    Svg {
        src: PathBuf,
        edit: EditDoc,
        scale: u32,
    },
    /// One decoded frame of a clip, pulled out the way a [`VideoFrameJob`]
    /// pulls it.
    VideoFrame {
        src: PathBuf,
        at_us: i64,
        edit: EditDoc,
        device: egui_wgpu::wgpu::Device,
        queue: egui_wgpu::wgpu::Queue,
    },
}

/// One frame of a clip, saved as a picture.
pub struct VideoFrameJob {
    pub dest: PathBuf,
    pub format: Format,
    /// The clip to pull the frame out of, and where in it.
    pub src: PathBuf,
    pub at_us: i64,
    /// A snapshot of the document, applied by the still bake exactly as it is
    /// for a photograph — which is what makes `Alt`+`s` save the frame *with*
    /// the crop, grade and annotations that are on screen.
    pub edit: EditDoc,
    /// The app's own wgpu device, cloned: the NV12→RGBA conversion is the
    /// preview's own shader, so the saved pixel is the previewed pixel.
    pub device: egui_wgpu::wgpu::Device,
    pub queue: egui_wgpu::wgpu::Queue,
}

/// One turntable save (§6 M14).
pub struct TurntableJob {
    pub plan: crate::turntable::Plan,
    /// The app's own wgpu device and queue, cloned: the turn is rendered by the
    /// same pipeline the window is, so a frame of the file is a frame of the
    /// screen.
    pub device: egui_wgpu::wgpu::Device,
    pub queue: egui_wgpu::wgpu::Queue,
}

/// One animated-still save (§6 M6). Like [`StillJob`] it shares the library's
/// decoded frames rather than copying them — a 60-frame 800×600 animation is
/// 115 MB — and owns a snapshot of the document.
pub struct AnimJob {
    pub dest: PathBuf,
    pub format: AnimFormat,
    pub anim: Arc<Animation>,
    pub orientation: dlv_doc::Orientation,
    pub edit: EditDoc,
    pub overwrite: bool,
}

/// A video or audio save (§6 M5).
pub struct VideoJob {
    pub plan: crate::videoexport::Plan,
    pub overwrite: bool,
    /// The app's own wgpu device, cloned. `None` for an audio-only save, and
    /// for the stream copy — neither renders a frame.
    pub device: Option<egui_wgpu::wgpu::Device>,
    pub queue: Option<egui_wgpu::wgpu::Queue>,
}

/// One PDF save.
pub struct PdfJob {
    pub dest: PathBuf,
    /// The file to read the pages out of. A PDF save is the only one that
    /// re-opens its source: the pages are the document's own and there is no
    /// decoded form of them the app could have handed over.
    pub src: PathBuf,
    /// A snapshot, so drawing on while a save runs cannot change what is
    /// being written.
    pub edit: EditDoc,
    pub overwrite: bool,
    /// What *this write* does, as against what the document is — §6 M9's
    /// flatten.
    pub options: dlv_doc::pdfsave::Options,
}

/// One SVG save.
pub struct SvgJob {
    pub dest: PathBuf,
    /// The file to read the text out of. A drawing save is the second one that
    /// re-opens its source, and for a plainer reason than the PDF's: what is
    /// being written is that text with one group added to it.
    pub src: PathBuf,
    /// A snapshot, so drawing on while a save runs cannot change what is being
    /// written.
    pub edit: EditDoc,
    pub overwrite: bool,
}

/// A drawing, written out as a picture.
pub struct SvgImageJob {
    pub src: PathBuf,
    pub dest: PathBuf,
    pub format: Format,
    /// How many times the drawing's own size the raster is.
    pub scale: u32,
    pub edit: EditDoc,
}

/// A PDF's pages, written out as pictures.
pub struct PdfImagesJob {
    pub src: PathBuf,
    /// Which pages, zero-based, and where each one goes — the two are the same
    /// length by construction (`dlv_doc::naming::next_versioned_set`).
    pub pages: Vec<usize>,
    pub dests: Vec<PathBuf>,
    pub format: Format,
    pub dpi: u32,
    /// A snapshot of the document, applied before anything is rasterized — so
    /// what comes out is the page that would have been *saved*.
    pub edit: EditDoc,
    /// The password a protected PDF was opened with, for the worker's own
    /// open. Never logged or shown.
    pub password: Option<String>,
}

/// One still save.
pub struct StillJob {
    pub dest: PathBuf,
    pub format: Format,
    /// The decoded picture — the library's own buffer, shared rather than
    /// copied: a 4000×3000 still is 48 MB and a save must not pay a memcpy of
    /// it on the event loop.
    pub frame: Arc<Frame>,
    /// A snapshot, so editing on while a save runs cannot change what is being
    /// written.
    pub edit: EditDoc,
    /// True for `S` — the toast says "overwrote", not "saved as".
    pub overwrite: bool,
    /// The file the picture came from, whose EXIF a JPEG takes with it
    /// (`save::save_cancellable_with_exif`). `None` for a picture that was
    /// never a file with EXIF of its own — a model's render.
    pub exif_from: Option<PathBuf>,
}

/// "Stop what you are doing", shared with the worker thread.
///
/// A high-water mark rather than a flag, because a cancel has to mean *these*
/// jobs and not "everything from now on": it records the last job that had been
/// submitted when the button was pressed, so a save started a moment later runs
/// normally. One number covers both halves of the problem — a queued job is
/// dropped before it starts, and a running one is stopped at its next progress
/// tick.
#[derive(Clone, Default)]
pub struct Cancel(Arc<AtomicU64>);

impl Cancel {
    fn is_canceled(&self, seq: u64) -> bool {
        self.0.load(Ordering::Relaxed) >= seq
    }

    fn cancel_through(&self, seq: u64) {
        self.0.fetch_max(seq, Ordering::Relaxed);
    }
}

/// What came back.
pub enum Done {
    Ok {
        dest: PathBuf,
        /// **Every** file the job wrote — `dest` alone for all of them except
        /// a page set. The toast still names `dest`; this is for the caller
        /// that has to fold the new files back into the folder's index, which
        /// cares about all forty pages and not just the first.
        dests: Vec<PathBuf>,
        bytes: u64,
        millis: u64,
        overwrite: bool,
        /// A stream copy's worst keyframe snap, when there was one (§6 M5).
        snap_us: Option<i64>,
    },
    /// A long job reporting in: 0..=1 through the file it is writing.
    Progress {
        name: String,
        fraction: f32,
    },
    /// Stopped on request. Not a failure — every writer here is
    /// temp-then-rename, so nothing was left behind and nothing was replaced.
    Canceled {
        name: String,
    },
    /// A print the scheduler took. Not an `Ok`: nothing was written that the
    /// app has to know about, and "sent" is all that can honestly be said —
    /// whether the paper comes out is the printer's business from here.
    Printed {
        name: String,
        printer: String,
        /// The queue's id for it (`brother-12`), when `lp` said one.
        job_id: Option<String>,
    },
    /// A print that did not go. Not a `Failed`: a failed save leaves the
    /// session it was meant to clean still dirty, but a print writes nothing
    /// the app has to reconcile, so a failed one has nothing to undo either.
    PrintFailed(String),
    /// A print stopped before `lp` had it. Not a `Canceled`, for the same
    /// reason: the document is exactly as it was, and so is the session.
    PrintCanceled {
        name: String,
    },
    Failed(String),
}

impl Done {
    /// The toast text (§6 M4: filename + size).
    pub fn message(&self) -> String {
        match self {
            Done::Ok {
                dest,
                bytes,
                millis,
                overwrite,
                snap_us,
                ..
            } => {
                let name = dest
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let verb = if *overwrite { "Overwrote" } else { "Saved" };
                // A stream copy that moved a cut has to say so — the file is
                // not the cut that was asked for, and silence about that is
                // the one thing a keyframe-snapped save must not do.
                let snap = match snap_us {
                    Some(us) if *us > 0 => format!(
                        " · snapped {} to a keyframe",
                        crate::videoexport::snap_label(*us)
                    ),
                    Some(_) => " · on keyframes, exact".to_string(),
                    None => String::new(),
                };
                format!(
                    "{verb} {name} · {} · {}{snap}",
                    human_size(*bytes),
                    human_time(*millis)
                )
            }
            Done::Progress { name, fraction } => {
                format!("Saving {name}… {}%", (fraction * 100.0).round() as i32)
            }
            Done::Canceled { name } => format!("Canceled {name} — nothing was written"),
            Done::Printed {
                name,
                printer,
                job_id,
            } => match job_id {
                Some(id) => format!("Sent {name} to {printer} (job {id})"),
                None => format!("Sent {name} to {printer}"),
            },
            Done::PrintFailed(e) => format!("Print failed: {e}"),
            Done::PrintCanceled { name } => {
                format!("Canceled printing {name} — nothing was sent")
            }
            Done::Failed(e) => format!("Save failed: {e}"),
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Done::Failed(_) | Done::PrintFailed(_))
    }
}

/// Durations as a person reads them: milliseconds until it is worth a second.
pub fn human_time(millis: u64) -> String {
    if millis < 1000 {
        format!("{millis} ms")
    } else {
        format!("{:.1} s", millis as f64 / 1000.0)
    }
}

fn file_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Sizes as a person reads them: three significant figures, never more.
pub fn human_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KB {
        return format!("{bytes} B");
    }
    if b < KB * KB {
        return format!("{:.0} kB", b / KB);
    }
    format!("{:.1} MB", b / (KB * KB))
}

/// The names one job has claimed and not yet written.
///
/// **A reservation is a set, and it is released as one.** A page-set export
/// claims forty names at once (§6 M9), so "release *a* reservation when
/// something finishes" is wrong twice over: it can release a *different*
/// job's name — leaving two workers pointed at the same file — and it leaves
/// the other thirty-nine of a canceled set claimed forever, burning `-vN`
/// numbers for the rest of the session. So the whole set goes back together,
/// found by the sequence number the job was submitted with.
struct Reservation {
    /// `None` until the job that will write these names is submitted: the
    /// names are claimed by the Save-as card *before* there is a job to carry
    /// them, so that the card's preview and a second `s` agree about what the
    /// next version is.
    seq: Option<u64>,
    dests: Vec<PathBuf>,
}

/// The save side of the app: a request channel out, results in, and the list
/// of outputs already queued so `next_versioned` cannot hand out the same
/// `-vN` twice while the first one is still encoding.
pub struct Saver {
    tx: Sender<(u64, Job)>,
    rx: Receiver<(u64, Done)>,
    /// One entry per job's worth of names, released **whole** and by identity
    /// when that job finishes — see [`Reservation`].
    pending: Vec<Reservation>,
    /// Every job ever submitted gets one, so a cancel can name exactly the
    /// work that existed when it was asked for.
    submitted: u64,
    cancel: Cancel,
    /// Started and not yet answered. What tells the app whether there is
    /// anything to *offer* to cancel.
    running: usize,
}

impl Saver {
    pub fn new(waker: Waker) -> Saver {
        let (tx, job_rx) = mpsc::channel::<(u64, Job)>();
        let (done_tx, rx) = mpsc::channel::<(u64, Done)>();
        let cancel = Cancel::default();
        let worker_cancel = cancel.clone();
        std::thread::spawn(move || {
            for (seq, job) in job_rx {
                let t = Instant::now();
                let dest = job.dest().to_path_buf();
                // Taken before the match consumes `job` — the result has to
                // carry the whole set, and by then there is no job to ask.
                let dests = job.dests();
                let overwrite = job.overwrite();
                // A print ends in its own `Done`s, failures included: the app
                // must not read one as a save that did not happen.
                let is_print = matches!(job, Job::Print(_));
                let name = file_name(&dest);
                // A cancel that arrives while this job is still queued costs
                // nothing at all: it never starts.
                if worker_cancel.is_canceled(seq) {
                    let done = if is_print {
                        Done::PrintCanceled { name }
                    } else {
                        Done::Canceled { name }
                    };
                    if done_tx.send((seq, done)).is_err() {
                        return;
                    }
                    waker();
                    continue;
                }
                let stop = worker_cancel.clone();
                // Which printer took it and what it called the job — set only
                // by a print, and what tells its `Ok` apart from a save's.
                let mut printed: Option<(String, Option<String>)> = None;
                // A panic while reading the source fails this job only; the
                // worker goes on to the next one.
                let result: Result<Option<i64>, String> =
                    crate::state::contain(&dest, || match job {
                        Job::Still(j) => write_still(
                            &j.dest,
                            j.format,
                            &j.frame,
                            &j.edit,
                            j.exif_from.as_deref(),
                            &|| stop.is_canceled(seq),
                        )
                        .map(|()| None),
                        Job::Animated(j) => {
                            // Every frame is a full bake and an encode, so this is
                            // the second job kind that has to count itself out
                            // loud (§6 M6's "frame n/N").
                            let tx = done_tx.clone();
                            let waker = waker.clone();
                            let name = name.clone();
                            let frames = j.anim.frames.len().max(1);
                            let mut last = -1i32;
                            let stop = stop.clone();
                            let mut report = move |f: f32| {
                                if stop.is_canceled(seq) {
                                    return false;
                                }
                                let n = (f * frames as f32).round() as i32;
                                if n == last {
                                    return true;
                                }
                                last = n;
                                let _ = tx.send((
                                    seq,
                                    Done::Progress {
                                        name: name.clone(),
                                        fraction: f,
                                    },
                                ));
                                waker();
                                true
                            };
                            animsave::save_animation(
                                &j.dest,
                                j.format,
                                &j.anim,
                                j.orientation,
                                &j.edit,
                                &mut report,
                            )
                            .map(|_| None)
                            .map_err(|e| e.to_string())
                        }
                        Job::Pdf(j) => {
                            dlv_doc::pdfsave::save_with(&j.src, &j.dest, &j.edit, j.options)
                                .map(|_| None)
                                .map_err(|e| e.to_string())
                        }
                        Job::Svg(j) => dlv_doc::svgsave::save(&j.src, &j.dest, &j.edit)
                            .map(|_| None)
                            .map_err(|e| e.to_string()),
                        Job::SvgImage(j) => dlv_doc::svgsave::export_image(
                            &j.src,
                            &j.edit,
                            j.scale,
                            j.format,
                            &j.dest,
                            &|| stop.is_canceled(seq),
                        )
                        .map(|_| None)
                        .map_err(|e| e.to_string()),
                        Job::PdfImages(j) => {
                            // Every page is a render and an encode, so this is the
                            // third job kind that has to count itself out loud.
                            let tx = done_tx.clone();
                            let waker = waker.clone();
                            let name = name.clone();
                            let stop = stop.clone();
                            let mut report = move |f: f32| {
                                if stop.is_canceled(seq) {
                                    return false;
                                }
                                let _ = tx.send((
                                    seq,
                                    Done::Progress {
                                        name: name.clone(),
                                        fraction: f,
                                    },
                                ));
                                waker();
                                true
                            };
                            dlv_doc::pdfsave::export_pages(
                                &j.src,
                                j.password.as_deref(),
                                &j.edit,
                                &j.pages,
                                j.dpi,
                                j.format,
                                &j.dests,
                                &mut report,
                            )
                            .map(|_| None)
                            .map_err(|e| e.to_string())
                        }
                        Job::VideoFrame(j) => write_video_frame(
                            &j.src,
                            j.at_us,
                            &j.device,
                            &j.queue,
                            j.format,
                            &j.dest,
                            &j.edit,
                            &|| stop.is_canceled(seq),
                        )
                        .map(|()| None),
                        Job::Print(j) => {
                            let printer = j.request.printer.clone();
                            print(*j, &|| stop.is_canceled(seq)).map(|job_id| {
                                printed = Some((printer, job_id));
                                None
                            })
                        }
                        Job::Turntable(j) => {
                            // A turn is a hundred renders and an encode, so it
                            // counts itself out loud like every other long job.
                            let tx = done_tx.clone();
                            let waker = waker.clone();
                            let name = name.clone();
                            let stop = stop.clone();
                            let mut report = move |f: f32| {
                                if stop.is_canceled(seq) {
                                    return false;
                                }
                                let _ = tx.send((
                                    seq,
                                    Done::Progress {
                                        name: name.clone(),
                                        fraction: f,
                                    },
                                ));
                                waker();
                                true
                            };
                            crate::turntable::run(&j.plan, &j.device, &j.queue, &mut report)
                                .map(|_| None)
                        }
                        Job::Video(j) => {
                            // A long job reports in as it goes; the toast is the
                            // only place a five-second encode is visible.
                            let tx = done_tx.clone();
                            let waker = waker.clone();
                            let name = name.clone();
                            let stop = stop.clone();
                            let mut report = move |f: f32| {
                                if stop.is_canceled(seq) {
                                    return false;
                                }
                                let _ = tx.send((
                                    seq,
                                    Done::Progress {
                                        name: name.clone(),
                                        fraction: f,
                                    },
                                ));
                                waker();
                                true
                            };
                            crate::videoexport::run(
                                &j.plan,
                                j.device.as_ref(),
                                j.queue.as_ref(),
                                &mut report,
                            )
                            .map(|o| o.snap_us)
                        }
                    })
                    .and_then(|r| r);
                let done = match (result, printed) {
                    (Ok(_), Some((printer, job_id))) => {
                        log::info!(
                            "t+{:>6.1}ms  printed  {name} on {printer} as {} in {:.0}ms",
                            crate::since_start_ms(),
                            job_id.as_deref().unwrap_or("an unnamed job"),
                            t.elapsed().as_secs_f32() * 1e3
                        );
                        Done::Printed {
                            name,
                            printer,
                            job_id,
                        }
                    }
                    (Ok(snap_us), None) => {
                        let bytes = std::fs::metadata(&dest).map(|m| m.len()).unwrap_or(0);
                        log::info!(
                            "t+{:>6.1}ms  saved  {} ({bytes} bytes) in {:.0}ms",
                            crate::since_start_ms(),
                            dest.display(),
                            t.elapsed().as_secs_f32() * 1e3
                        );
                        Done::Ok {
                            dest,
                            dests,
                            bytes,
                            millis: t.elapsed().as_millis() as u64,
                            overwrite,
                            snap_us,
                        }
                    }
                    // A cancel unwinds through the same `Err` every real
                    // failure does — the two paths are told apart here, once,
                    // rather than by every writer growing a second return type.
                    (Err(e), _) if crate::videoexport::is_canceled(&e) || e == "canceled" => {
                        if is_print {
                            log::info!("print {} canceled", dest.display());
                            Done::PrintCanceled { name }
                        } else {
                            log::info!("save {} canceled", dest.display());
                            Done::Canceled { name }
                        }
                    }
                    (Err(e), _) => {
                        if is_print {
                            log::warn!("print {}: {e}", dest.display());
                            Done::PrintFailed(e)
                        } else {
                            log::warn!("save {}: {e}", dest.display());
                            Done::Failed(e)
                        }
                    }
                };
                if done_tx.send((seq, done)).is_err() {
                    return;
                }
                waker();
            }
        });
        Saver {
            tx,
            rx,
            pending: Vec::new(),
            submitted: 0,
            cancel,
            running: 0,
        }
    }

    /// The path `s` would write for `source` with extension `ext`, reserving
    /// it so a second `s` before the first finishes lands on `-v2`.
    pub fn reserve_ext(&mut self, source: &Path, ext: &str) -> PathBuf {
        let dest = dlv_doc::naming::next_versioned_for(source, ext, &self.claimed());
        self.pending.push(Reservation {
            seq: None,
            dests: vec![dest.clone()],
        });
        dest
    }

    /// The whole of a page set's names (§6 M9), reserved together so a second
    /// export before the first finishes lands on the next version rather than
    /// fighting for this one.
    pub fn reserve_page_set(&mut self, source: &Path, ext: &str, pages: usize) -> Vec<PathBuf> {
        let dir = source.parent().unwrap_or_else(|| Path::new("."));
        let stem = source
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("untitled");
        let set = dlv_doc::naming::next_versioned_set(dir, stem, ext, pages, &self.claimed());
        self.pending.push(Reservation {
            seq: None,
            dests: set.clone(),
        });
        set
    }

    /// Every name claimed and not yet written, flat — which is the shape
    /// `dlv_doc::naming` wants when it asks what is already spoken for.
    fn claimed(&self) -> Vec<PathBuf> {
        self.pending
            .iter()
            .flat_map(|r| r.dests.iter().cloned())
            .collect()
    }

    /// The set's names, without reserving them — the Save-as card's preview
    /// line, which must not consume a version every time an arrow key moves.
    pub fn peek_page_set(&self, source: &Path, ext: &str, pages: usize) -> Vec<PathBuf> {
        let dir = source.parent().unwrap_or_else(|| Path::new("."));
        let stem = source
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("untitled");
        dlv_doc::naming::next_versioned_set(dir, stem, ext, pages, &self.claimed())
    }

    /// The path `s` *would* write, without reserving it — for the export
    /// dialog's preview line, which must not consume a version number every
    /// time an arrow key is pressed. By extension rather than by `Format`,
    /// because the containers a clip is written as are not `Format`s.
    pub fn peek_ext(&self, source: &Path, ext: &str) -> PathBuf {
        dlv_doc::naming::next_versioned_for(source, ext, &self.claimed())
    }

    /// Queue `job`. The number returned is the one its result comes back
    /// with from [`Saver::poll`], which is how the app tells which of its
    /// saves a result is the end of.
    pub fn submit(&mut self, job: Job) -> u64 {
        self.submitted += 1;
        self.running += 1;
        // The job's names are given the sequence number that will come back
        // with its result, so the reservation is released by *identity* rather
        // than by whichever entry happens to be last. A job whose destination
        // was never reserved — an overwrite writes the file it was read from —
        // gets an entry of its own here, so that every result has exactly one
        // to release.
        let dests = job.dests();
        let seq = self.submitted;
        match self
            .pending
            .iter_mut()
            .find(|r| r.seq.is_none() && r.dests == dests)
        {
            Some(reservation) => reservation.seq = Some(seq),
            None => self.pending.push(Reservation {
                seq: Some(seq),
                dests,
            }),
        }
        if self.tx.send((seq, job)).is_err() {
            self.running -= 1;
            // No result will ever come back to release the names this job just
            // claimed, so they are released here — a worker that has gone must
            // not cost every later save a version number.
            self.pending.retain(|r| r.seq != Some(seq));
            log::warn!("the save worker is gone");
        }
        seq
    }

    /// Is there a save in flight to offer a Cancel for?
    pub fn is_busy(&self) -> bool {
        self.running > 0
    }

    /// Stop everything submitted so far. A save started *after* this call runs
    /// normally, which is what makes the button safe to press: it cancels the
    /// save you can see, not saving in general.
    pub fn cancel_all(&mut self) {
        if self.running == 0 {
            return;
        }
        log::info!("save: canceling {} job(s)", self.running);
        self.cancel.cancel_through(self.submitted);
    }

    /// Drain finished jobs, each with the number [`Saver::submit`] gave it.
    pub fn poll(&mut self) -> Vec<(u64, Done)> {
        let mut out = Vec::new();
        while let Ok((seq, done)) = self.rx.try_recv() {
            if let Done::Progress { .. } = &done {
                out.push((seq, done));
                continue;
            }
            self.running = self.running.saturating_sub(1);
            // **However it ended, the job gives back exactly what it claimed.**
            // A finished set has written its files, so its names are on disk
            // and `next_versioned` will see them there; a failed or canceled
            // one wrote nothing, so its names are free again. Either way it is
            // *this* job's set that goes, and no other job's.
            self.pending.retain(|r| r.seq != Some(seq));
            out.push((seq, done));
        }
        out
    }
}

/// The still bake and encode, into `dest` — the whole of a [`StillJob`], and
/// the first half of a print of a picture. `exif_from` is a file save's
/// source, whose EXIF a JPEG carries; a print's temp file carries none.
fn write_still(
    dest: &Path,
    format: Format,
    frame: &Frame,
    edit: &EditDoc,
    exif_from: Option<&Path>,
    canceled: &dyn Fn() -> bool,
) -> Result<(), String> {
    match exif_from {
        Some(from) => save::save_cancellable_with_exif(
            dest,
            format,
            frame.width,
            frame.height,
            frame.source(),
            frame.orientation,
            edit,
            from,
            canceled,
        ),
        None => save::save_cancellable(
            dest,
            format,
            frame.width,
            frame.height,
            frame.source(),
            frame.orientation,
            edit,
            canceled,
        ),
    }
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// Pull one frame out of a clip and bake it into `dest` — the whole of a
/// [`VideoFrameJob`], and the first half of a print of one.
#[allow(clippy::too_many_arguments)] // a VideoFrameJob, unpacked: a print has no job struct to pass
fn write_video_frame(
    src: &Path,
    at_us: i64,
    device: &egui_wgpu::wgpu::Device,
    queue: &egui_wgpu::wgpu::Queue,
    format: Format,
    dest: &Path,
    edit: &EditDoc,
    canceled: &dyn Fn() -> bool,
) -> Result<(), String> {
    let (w, h, rgba) = crate::videoexport::grab_frame(src, at_us, device, queue)?;
    save::save_cancellable(
        dest,
        format,
        w,
        h,
        save::Source::Srgb(&rgba),
        // A decoded video frame is upright: rotation metadata in a container
        // is M5's problem, and the preview does not apply one either.
        dlv_doc::Orientation::Normal,
        edit,
        canceled,
    )
    .map(|_| ())
    .map_err(|e| e.to_string())
}

/// A print, start to finish: make the file `lp` is going to read, hand it
/// over, and take the file away again however that went.
///
/// The temp file lives in the process's private scratch folder
/// ([`crate::scratch_dir`]), named after the source (`photo.png` for `photo.jpg`), because the
/// name is what `lp` would otherwise show in places the title does not reach.
/// It goes the moment `lp` returns: by then the spool has its own copy, or
/// there was never going to be one.
///
/// **A PDF is never handed over as itself.** Its pages are drawn by pdfium,
/// as the viewer draws them, into a PDF of pictures ([`print_pages`]), so
/// what comes out of the printer is what was on screen whatever CUPS's own
/// PDF code can read (`dlv_doc::printpdf` says why that matters). An edited
/// one is written first, through the save's own path, and drawn from that.
fn print(job: PrintJob, canceled: &dyn Fn() -> bool) -> Result<Option<String>, String> {
    let PrintJob {
        source,
        mut request,
        display_name,
    } = job;
    // A render of a possibly private document goes only where no other user
    // can read it, even briefly.
    let dir = crate::scratch_dir()?;
    let stem = Path::new(&display_name)
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("print");
    let ext = match source {
        PrintSource::Pdf { .. } => "pdf",
        _ => "png",
    };
    let temp = dir.join(format!("{stem}.{ext}"));
    // The edited copy a PDF's pages are drawn from, removed with the rest.
    let mut edited: Option<PathBuf> = None;
    let written = match &source {
        PrintSource::Still { frame, edit } => {
            write_still(&temp, Format::Png, frame, edit, None, canceled)
        }
        PrintSource::Pdf {
            src,
            edit,
            password,
        } => {
            let from = match edit.is_clean() {
                true => Ok(src.clone()),
                // A save's own write — `s` never flattens, so neither does this.
                false => {
                    let copy = dir.join(format!("{stem}-edited.pdf"));
                    edited = Some(copy.clone());
                    dlv_doc::pdfsave::save_with(
                        src,
                        &copy,
                        edit,
                        dlv_doc::pdfsave::Options::default(),
                    )
                    .map(|_| copy)
                    .map_err(|e| e.to_string())
                }
            };
            // The edited copy is written unencrypted; only the source
            // itself needs the password.
            let password = password.as_deref().filter(|_| edited.is_none());
            from.and_then(|from| print_pages(&from, password, &temp, &mut request, canceled))
        }
        PrintSource::Svg { src, edit, scale } => {
            dlv_doc::svgsave::export_image(src, edit, *scale, Format::Png, &temp, canceled)
                .map(|_| ())
                .map_err(|e| e.to_string())
        }
        PrintSource::VideoFrame {
            src,
            at_us,
            edit,
            device,
            queue,
        } => write_video_frame(
            src,
            *at_us,
            device,
            queue,
            Format::Png,
            &temp,
            edit,
            canceled,
        ),
    };
    // The last moment a cancel still means nothing happened: after `lp`, the
    // job is the scheduler's.
    let result = written.and_then(|()| match canceled() {
        true => Err("canceled".to_string()),
        false => crate::cups::send(&request, &temp),
    });
    let _ = std::fs::remove_file(&temp);
    if let Some(edited) = edited {
        let _ = std::fs::remove_file(edited);
    }
    result
}

/// The dots a PDF's pages are drawn at: 600, the resolution of the laser
/// printers this is for, and 300 for a draft, which is what a draft is for.
fn print_dpi(quality: Option<&str>) -> f32 {
    match quality {
        Some(q) if q.eq_ignore_ascii_case("draft") => 300.0,
        _ => 600.0,
    }
}

/// Draw `from`'s pages into `out` for the printer: the pages `request`
/// names, or all of them, in gray when it says gray. The page list is taken
/// off the request, since `out` holds those pages and no others, and a list
/// `lp` read again would count into the wrong ones.
fn print_pages(
    from: &Path,
    password: Option<&str>,
    out: &Path,
    request: &mut crate::cups::LpRequest,
    canceled: &dyn Fn() -> bool,
) -> Result<(), String> {
    // The dialog checked the list against the page count; the drawing checks
    // every page it is asked for again.
    let pages = request
        .pages
        .take()
        .map(|list| crate::cups::page_list(&list, usize::MAX));
    let raster = dlv_doc::printpdf::Raster {
        dpi: print_dpi(request.quality.as_deref()),
        gray: request.gray,
    };
    dlv_doc::printpdf::write(from, password, out, pages.as_deref(), raster, canceled)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

// ── The preview bake ────────────────────────────────────────────────────────

/// What came back from the preview baker. `baked` is `None` when the bake
/// failed, which is a fact the app has to hear: the answer it was showing
/// belongs to a document that no longer exists, and going quiet would leave it
/// on screen for good.
pub struct BakeDone {
    pub path: PathBuf,
    pub doc: EditDoc,
    pub baked: Option<save::Baked>,
}

/// One request, and the pixels to run it on.
struct BakeRequest {
    path: PathBuf,
    doc: EditDoc,
    frame: Arc<Frame>,
}

/// Preview mode's exact answer, off the event loop.
///
/// The same `save::bake` the file gets, on the same pixels — but a 60-megapixel
/// photograph is hundreds of milliseconds of it, and on the event loop that is
/// hundreds of milliseconds of frozen window, re-paid on every keystroke that
/// changes the document.
///
/// **A single-slot mailbox, not a queue.** Only the newest document is worth
/// baking: if three edits land while one bake runs, the first two are answers
/// nobody will ever see. Submitting *replaces* whatever is waiting, so the
/// worker always picks up the latest, and at most one stale result is ever in
/// flight — the app drops it on arrival by comparing the document it carries
/// against the one on screen.
pub struct PreviewBaker {
    slot: Arc<(Mutex<Option<BakeRequest>>, Condvar)>,
    rx: Receiver<BakeDone>,
    /// The last thing handed over, so the app's per-frame "is this baked yet"
    /// does not re-submit the job already running.
    asked: Option<(PathBuf, EditDoc)>,
}

impl PreviewBaker {
    pub fn new(waker: Waker) -> PreviewBaker {
        let slot: Arc<(Mutex<Option<BakeRequest>>, Condvar)> =
            Arc::new((Mutex::new(None), Condvar::new()));
        let (tx, rx) = mpsc::channel();
        let mailbox = slot.clone();
        std::thread::spawn(move || loop {
            let job = {
                let (lock, ready) = &*mailbox;
                let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(job) = slot.take() {
                        break job;
                    }
                    slot = ready.wait(slot).unwrap_or_else(|e| e.into_inner());
                }
            };
            // From the camera data when the still is a developed RAW: the
            // neutral develop beside it is for drawing, not for grading.
            let bake = || {
                save::bake_source(
                    job.frame.width,
                    job.frame.height,
                    job.frame.source(),
                    job.frame.orientation,
                    &job.doc,
                )
                .map_err(|e| e.to_string())
            };
            // A panic in the bake is a failed bake, not a dead baker.
            let baked = match crate::state::contain(&job.path, bake).and_then(|r| r) {
                Ok(baked) => Some(baked),
                Err(e) => {
                    log::warn!("preview bake: {e}");
                    None
                }
            };
            let done = BakeDone {
                path: job.path,
                doc: job.doc,
                baked,
            };
            if tx.send(done).is_err() {
                return;
            }
            waker();
        });
        PreviewBaker {
            slot,
            rx,
            asked: None,
        }
    }

    /// Has this exact bake already been asked for? The question the draw asks
    /// every frame, and the reason a bake is submitted once rather than sixty
    /// times a second while it runs.
    pub fn asked_for(&self, path: &Path, doc: &EditDoc) -> bool {
        self.asked
            .as_ref()
            .is_some_and(|(p, d)| p == path && d == doc)
    }

    pub fn submit(&mut self, path: PathBuf, doc: EditDoc, frame: Arc<Frame>) {
        let request = BakeRequest {
            path: path.clone(),
            doc: doc.clone(),
            frame,
        };
        let (lock, ready) = &*self.slot;
        {
            let mut slot = lock.lock().unwrap_or_else(|e| e.into_inner());
            // Whatever was waiting is superseded, not queued behind.
            *slot = Some(request);
        }
        ready.notify_one();
        self.asked = Some((path, doc));
    }

    /// The newest finished bake. Anything older in the channel is a document
    /// two edits ago and is dropped here rather than uploaded and replaced.
    ///
    /// The outstanding question is closed **only by its own answer**: an
    /// undo back through a document that has already been baked once must be
    /// able to ask for it again, and a job still running must not be asked for
    /// twice.
    pub fn poll(&mut self) -> Option<BakeDone> {
        let done = self.rx.try_iter().last()?;
        if self
            .asked
            .as_ref()
            .is_some_and(|(p, d)| *p == done.path && *d == done.doc)
        {
            self.asked = None;
        }
        Some(done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_read_like_sizes() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(999), "999 B");
        assert_eq!(human_size(2048), "2 kB");
        assert_eq!(human_size(1024 * 1024 * 3 / 2), "1.5 MB");
    }

    #[test]
    fn the_toast_names_the_file_and_its_size() {
        let done = Done::Ok {
            dest: PathBuf::from("/tmp/shot-v1.png"),
            dests: vec![PathBuf::from("/tmp/shot-v1.png")],
            bytes: 4096,
            millis: 12,
            overwrite: false,
            snap_us: None,
        };
        assert_eq!(done.message(), "Saved shot-v1.png · 4 kB · 12 ms");
        assert!(!done.is_error());
        let done = Done::Ok {
            dest: PathBuf::from("/tmp/shot.png"),
            dests: vec![PathBuf::from("/tmp/shot.png")],
            bytes: 4096,
            millis: 12,
            overwrite: true,
            snap_us: None,
        };
        assert!(done.message().starts_with("Overwrote shot.png"));
        assert!(Done::Failed("no disk".into()).is_error());
    }

    /// A stream copy has to admit it moved the cut.
    #[test]
    fn a_snapped_save_says_how_far_it_snapped() {
        let done = Done::Ok {
            dest: PathBuf::from("/tmp/clip-v1.mp4"),
            dests: vec![PathBuf::from("/tmp/clip-v1.mp4")],
            bytes: 2048,
            millis: 1500,
            overwrite: false,
            snap_us: Some(400_000),
        };
        assert_eq!(
            done.message(),
            "Saved clip-v1.mp4 · 2 kB · 1.5 s · snapped 400 ms to a keyframe"
        );
        let done = Done::Ok {
            dest: PathBuf::from("/tmp/clip-v1.mp4"),
            dests: vec![PathBuf::from("/tmp/clip-v1.mp4")],
            bytes: 2048,
            millis: 90,
            overwrite: false,
            snap_us: Some(0),
        };
        assert!(done.message().ends_with("· on keyframes, exact"));
    }

    #[test]
    fn a_running_job_counts_up() {
        let done = Done::Progress {
            name: "clip-v1.mp4".into(),
            fraction: 0.427,
        };
        assert_eq!(done.message(), "Saving clip-v1.mp4… 43%");
        assert!(!done.is_error());
    }

    /// The cancel: a queued job never starts, nothing lands on disk, and the
    /// reservation it was holding comes back.
    #[test]
    fn a_canceled_save_writes_nothing_and_gives_its_name_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("shot.png");
        let mut saver = Saver::new(Arc::new(|| {}));
        assert!(!saver.is_busy(), "a fresh saver has nothing to cancel");

        // An avif, because it is the slow one: this has to be canceled before
        // the worker can possibly have finished it.
        let dest = saver.reserve_ext(&source, "avif");
        saver.submit(Job::Still(StillJob {
            dest: dest.clone(),
            format: Format::Avif { crf: 35, speed: 4 },
            frame: Arc::new(Frame {
                width: 640,
                height: 480,
                rgba: [90u8, 90, 90, 255].repeat(640 * 480),
                orientation: dlv_doc::Orientation::Normal,
                kind: dlv_doc::DocKind::Still,
                raw: None,
                profile: None,
            }),
            edit: EditDoc::default(),
            overwrite: false,
            exif_from: None,
        }));
        assert!(saver.is_busy());
        saver.cancel_all();

        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        let mut results = Vec::new();
        while results.is_empty() && Instant::now() < deadline {
            results = saver
                .poll()
                .into_iter()
                .map(|(_, d)| d)
                .filter(|d| !matches!(d, Done::Progress { .. }))
                .collect();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(results.len(), 1);
        assert!(
            matches!(&results[0], Done::Canceled { name } if name == "shot-v1.avif"),
            "{}",
            results[0].message()
        );
        assert!(!results[0].is_error(), "a cancel is not a failure");
        assert!(!dest.exists(), "a canceled save left a file behind");
        assert!(!saver.is_busy());
        // The reservation was released, so the next save is -v1 again.
        assert_eq!(
            saver.peek_ext(&source, "avif"),
            dir.path().join("shot-v1.avif")
        );
    }

    /// A page set reserves forty names and has to give back **all** of them —
    /// and only its own. Releasing "a" reservation per result was wrong in both
    /// directions at once: a canceled set left the rest of its names claimed
    /// for the session, and the one it did release could belong to a job that
    /// was still going to write it.
    #[test]
    fn a_canceled_page_set_gives_back_every_name_and_nobody_elses() {
        let dir = tempfile::tempdir().expect("tempdir");
        let doc = dir.path().join("doc.pdf");
        let shot = dir.path().join("shot.png");
        let mut saver = Saver::new(Arc::new(|| {}));

        // A three-page export, of a document that is not there: whether the
        // cancel catches it before it starts or the open fails first, nothing
        // is written and all three names come back.
        let set = saver.reserve_page_set(&doc, "png", 3);
        assert_eq!(set.len(), 3);
        saver.submit(Job::PdfImages(Box::new(PdfImagesJob {
            src: doc.clone(),
            pages: vec![0, 1, 2],
            dests: set.clone(),
            format: Format::Png,
            dpi: 150,
            edit: EditDoc::default(),
            password: None,
        })));
        saver.cancel_all();

        // …and a save started *after* the cancel, which therefore runs. An
        // avif, because it is the slow one: it is still encoding while the
        // assertions below are made, so its name is still spoken for.
        let avif = saver.reserve_ext(&shot, "avif");
        saver.submit(Job::Still(StillJob {
            dest: avif.clone(),
            format: Format::Avif { crf: 35, speed: 4 },
            frame: Arc::new(Frame {
                width: 640,
                height: 480,
                rgba: (0..640 * 480)
                    .flat_map(|i| [(i % 251) as u8, (i % 97) as u8, (i % 37) as u8, 255])
                    .collect(),
                orientation: dlv_doc::Orientation::Normal,
                kind: dlv_doc::DocKind::Still,
                raw: None,
                profile: None,
            }),
            edit: EditDoc::default(),
            overwrite: false,
            exif_from: None,
        }));

        let deadline = Instant::now() + std::time::Duration::from_secs(20);
        let mut results = Vec::new();
        while results.is_empty() && Instant::now() < deadline {
            results = saver
                .poll()
                .into_iter()
                .map(|(_, d)| d)
                .filter(|d| !matches!(d, Done::Progress { .. }))
                .collect();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(results.len(), 1, "the set answered once");
        assert!(
            !set.iter().any(|p| p.exists()),
            "a canceled set wrote a file"
        );
        // All three names are free again — the next export is `-v1`, not `-v2`.
        assert_eq!(
            saver.peek_page_set(&doc, "png", 3),
            vec![
                dir.path().join("doc-p1-v1.png"),
                dir.path().join("doc-p2-v1.png"),
                dir.path().join("doc-p3-v1.png"),
            ]
        );
        // …and the running save's name is **still** reserved, which is the
        // half that used to hand two workers the same file.
        assert_eq!(
            saver.peek_ext(&shot, "avif"),
            dir.path().join("shot-v2.avif")
        );
        assert!(saver.is_busy(), "the avif is still going");
        saver.cancel_all();
    }

    /// A cancel names the jobs that existed when it was asked for, and only
    /// those — pressing it must not poison every save for the rest of the run.
    #[test]
    fn a_save_submitted_after_the_cancel_still_runs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("shot.png");
        let mut saver = Saver::new(Arc::new(|| {}));
        let frame = || {
            Arc::new(Frame {
                width: 8,
                height: 8,
                rgba: [90u8, 90, 90, 255].repeat(8 * 8),
                orientation: dlv_doc::Orientation::Normal,
                kind: dlv_doc::DocKind::Still,
                raw: None,
                profile: None,
            })
        };
        saver.cancel_all(); // nothing in flight: a no-op, and it must stay one
        let dest = saver.reserve_ext(&source, "png");
        let seq = saver.submit(Job::Still(StillJob {
            dest: dest.clone(),
            format: Format::Png,
            frame: frame(),
            edit: EditDoc::default(),
            overwrite: false,
            exif_from: None,
        }));

        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let mut tagged = Vec::new();
        while tagged.is_empty() && Instant::now() < deadline {
            tagged = saver.poll();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        // The result comes back under the number its submit gave it.
        assert!(
            tagged.iter().all(|(n, _)| *n == seq),
            "tagged with its own job"
        );
        let results: Vec<Done> = tagged.into_iter().map(|(_, d)| d).collect();
        assert!(
            matches!(results.first(), Some(Done::Ok { .. })),
            "{}",
            results
                .first()
                .map(Done::message)
                .unwrap_or_else(|| "nothing came back".into())
        );
        assert!(dest.exists());
    }

    #[test]
    fn a_print_says_where_it_went() {
        let done = Done::Printed {
            name: "photo.jpg".into(),
            printer: "brother".into(),
            job_id: Some("brother-12".into()),
        };
        assert_eq!(done.message(), "Sent photo.jpg to brother (job brother-12)");
        assert!(!done.is_error());
        let done = Done::Printed {
            name: "photo.jpg".into(),
            printer: "brother".into(),
            job_id: None,
        };
        assert_eq!(done.message(), "Sent photo.jpg to brother");
    }

    /// A print that did not go says so as a print, not as a save.
    #[test]
    fn a_print_that_did_not_go_says_so() {
        let done = Done::PrintFailed("lp: no such printer".into());
        assert_eq!(done.message(), "Print failed: lp: no such printer");
        assert!(done.is_error());
        let done = Done::PrintCanceled {
            name: "photo.jpg".into(),
        };
        assert_eq!(
            done.message(),
            "Canceled printing photo.jpg — nothing was sent"
        );
        assert!(!done.is_error());
    }

    /// A one-page letter PDF whose page draws `content`, with a correct
    /// cross-reference table.
    fn tiny_pdf(content: &str) -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R >>".to_string(),
            format!(
                "<< /Length {} >>\nstream\n{content}\nendstream",
                content.len() + 1
            ),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", i + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    /// Prints through the real worker, one after another — they share the
    /// process's temp directory, so they are one test rather than several
    /// that could race each other for it. `lp` is never reached: a test build
    /// is always a dry run (`cups::send`).
    #[test]
    fn a_print_is_baked_sent_and_leaves_nothing_behind() {
        let mut saver = Saver::new(Arc::new(|| {}));
        let request = crate::cups::LpRequest {
            printer: "brother".into(),
            copies: 1,
            pages: None,
            page_size: Some("Letter".into()),
            orientation: crate::cups::Orientation::Auto,
            fit_to_page: true,
            color_model: None,
            gray: true,
            duplex: None,
            quality: None,
            title: "shot.png".into(),
        };
        let wait = |saver: &mut Saver| {
            let deadline = Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let results: Vec<Done> = saver
                    .poll()
                    .into_iter()
                    .map(|(_, d)| d)
                    .filter(|d| !matches!(d, Done::Progress { .. }))
                    .collect();
                if !results.is_empty() || Instant::now() > deadline {
                    return results;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        };

        // A still: baked to a temp PNG, sent, and the PNG gone again.
        saver.submit(Job::Print(Box::new(PrintJob {
            source: PrintSource::Still {
                frame: Arc::new(Frame {
                    width: 8,
                    height: 8,
                    rgba: [90u8, 90, 90, 255].repeat(8 * 8),
                    orientation: dlv_doc::Orientation::Normal,
                    kind: dlv_doc::DocKind::Still,
                    raw: None,
                    profile: None,
                }),
                edit: EditDoc::default(),
            },
            request: request.clone(),
            display_name: "shot.png".into(),
        })));
        let results = wait(&mut saver);
        assert_eq!(results.len(), 1);
        assert!(
            matches!(
                &results[0],
                Done::Printed { name, printer, job_id }
                    if name == "shot.png" && printer == "brother" && job_id.as_deref() == Some("dry-run")
            ),
            "{}",
            results[0].message()
        );
        let dir = crate::scratch_dir().expect("scratch dir");
        assert!(!dir.join("shot.png").exists(), "the temp file outlived lp");
        assert!(!saver.is_busy());
        // Nothing was reserved, so nothing is still claimed.
        assert!(saver.claimed().is_empty());

        // A PDF is drawn before it is sent, edited or not, so one that is
        // not there fails here rather than reaching `lp`.
        saver.submit(Job::Print(Box::new(PrintJob {
            source: PrintSource::Pdf {
                src: PathBuf::from("/nonexistent/doc.pdf"),
                edit: EditDoc::default(),
                password: None,
            },
            request: request.clone(),
            display_name: "doc.pdf".into(),
        })));
        let results = wait(&mut saver);
        assert!(
            matches!(&results[0], Done::PrintFailed(_)),
            "{}",
            results[0].message()
        );

        // One that is there is drawn and sent, and its pictures are gone
        // again — where this machine has pdfium to draw with.
        let real = tempfile::tempdir().expect("tempdir");
        let page = "q 0 0 0 rg 72 72 200 200 re f Q";
        let pdf = real.path().join("square.pdf");
        std::fs::write(&pdf, tiny_pdf(page)).expect("write a pdf");
        saver.submit(Job::Print(Box::new(PrintJob {
            source: PrintSource::Pdf {
                src: pdf,
                edit: EditDoc::default(),
                password: None,
            },
            request: crate::cups::LpRequest {
                pages: Some("1".into()),
                ..request.clone()
            },
            display_name: "square.pdf".into(),
        })));
        let results = wait(&mut saver);
        match &results[0] {
            Done::Printed { name, .. } => assert_eq!(name, "square.pdf"),
            Done::PrintFailed(e) => assert!(e.contains("libpdfium"), "{e}"),
            other => panic!("{}", other.message()),
        }
        assert!(!dir.join("square.pdf").exists(), "the pictures outlived lp");

        // …and an edited one is written first, through the save's own path —
        // which fails, here, on the same missing file a save would.
        let mut edit = EditDoc::default();
        edit.crop = Some(dlv_doc::edit::Rect {
            x0: 0.0,
            y0: 0.0,
            x1: 100.0,
            y1: 100.0,
        });
        saver.submit(Job::Print(Box::new(PrintJob {
            source: PrintSource::Pdf {
                src: PathBuf::from("/nonexistent/doc.pdf"),
                edit,
                password: None,
            },
            request,
            display_name: "doc.pdf".into(),
        })));
        let results = wait(&mut saver);
        assert!(
            matches!(&results[0], Done::PrintFailed(_)),
            "{}",
            results[0].message()
        );
        assert!(results[0].is_error());
        assert!(
            results[0].message().starts_with("Print failed:"),
            "{}",
            results[0].message()
        );
        assert!(!dir.join("doc.pdf").exists());
    }

    /// Two saves in a row, before either finishes, must not both be `-v1`.
    #[test]
    fn reservations_stop_two_saves_colliding() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("shot.png");
        let mut saver = Saver::new(Arc::new(|| {}));
        let first = saver.reserve_ext(&source, "png");
        let second = saver.reserve_ext(&source, "png");
        assert_eq!(first, dir.path().join("shot-v1.png"));
        assert_eq!(second, dir.path().join("shot-v2.png"));
        // Peeking does not consume one.
        assert_eq!(
            saver.peek_ext(&source, "png"),
            dir.path().join("shot-v3.png")
        );
        assert_eq!(
            saver.peek_ext(&source, "png"),
            dir.path().join("shot-v3.png")
        );
    }

    /// The end-to-end path: a real job, through the real worker, onto disk.
    #[test]
    fn a_job_lands_on_disk_and_reports_its_size() {
        use dlv_doc::edit::{AnnotOp, Rect, Style};

        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("shot.png");
        let mut saver = Saver::new(Arc::new(|| {}));
        let dest = saver.reserve_ext(&source, "png");

        let mut edit = EditDoc::default();
        edit.annots.push(
            AnnotOp::Rect {
                rect: Rect {
                    x0: 4.0,
                    y0: 4.0,
                    x1: 28.0,
                    y1: 20.0,
                },
                style: Style::default(),
                angle: 0.0,
            }
            .into(),
        );
        saver.submit(Job::Still(StillJob {
            dest: dest.clone(),
            format: Format::Png,
            frame: Arc::new(Frame {
                width: 32,
                height: 24,
                rgba: [90u8, 90, 90, 255].repeat(32 * 24),
                orientation: dlv_doc::Orientation::Normal,
                kind: dlv_doc::DocKind::Still,
                raw: None,
                profile: None,
            }),
            edit,
            overwrite: false,
            exif_from: None,
        }));

        // The worker is a thread; wait for it the way the event loop does not
        // have to (it gets a wakeup).
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let mut results = Vec::new();
        while results.is_empty() && Instant::now() < deadline {
            results = saver.poll().into_iter().map(|(_, d)| d).collect();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(results.len(), 1);
        assert!(!results[0].is_error(), "{}", results[0].message());
        assert!(dest.exists());
        // The reservation was released, so the next save is -v2 and not -v3.
        assert_eq!(
            saver.peek_ext(&source, "png"),
            dir.path().join("shot-v2.png")
        );

        let img = image::open(&dest).expect("decode").to_rgba8();
        assert_eq!(img.dimensions(), (32, 24));
        // The box is on the edge and not in the middle.
        assert_ne!(img.get_pixel(16, 4).0, [90, 90, 90, 255]);
        assert_eq!(img.get_pixel(16, 12).0, [90, 90, 90, 255]);
    }
}
