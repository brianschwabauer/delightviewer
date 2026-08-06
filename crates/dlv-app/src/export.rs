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

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Instant;

use dlv_doc::edit::EditDoc;
use dlv_doc::save::{self, Format};

use crate::state::{Frame, Waker};

/// One save.
pub struct Job {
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
}

/// What came back.
pub enum Done {
    Ok {
        dest: PathBuf,
        bytes: u64,
        millis: u64,
        overwrite: bool,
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
            } => {
                let name = dest
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let verb = if *overwrite { "Overwrote" } else { "Saved" };
                format!("{verb} {name} · {} · {millis} ms", human_size(*bytes))
            }
            Done::Failed(e) => format!("Save failed: {e}"),
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, Done::Failed(_))
    }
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

/// The save side of the app: a request channel out, results in, and the list
/// of outputs already queued so `next_versioned` cannot hand out the same
/// `-vN` twice while the first one is still encoding.
pub struct Saver {
    tx: Sender<Job>,
    rx: Receiver<Done>,
    pending: Vec<PathBuf>,
}

impl Saver {
    pub fn new(waker: Waker) -> Saver {
        let (tx, job_rx) = mpsc::channel::<Job>();
        let (done_tx, rx) = mpsc::channel::<Done>();
        std::thread::spawn(move || {
            for job in job_rx {
                let t = Instant::now();
                let result = save::save(
                    &job.dest,
                    job.format,
                    job.frame.width,
                    job.frame.height,
                    &job.frame.rgba,
                    job.frame.orientation,
                    &job.edit,
                );
                let done = match result {
                    Ok(bytes) => {
                        log::info!(
                            "t+{:>6.1}ms  saved  {} ({} bytes) in {:.0}ms",
                            crate::since_start_ms(),
                            job.dest.display(),
                            bytes,
                            t.elapsed().as_secs_f32() * 1e3
                        );
                        Done::Ok {
                            dest: job.dest,
                            bytes,
                            millis: t.elapsed().as_millis() as u64,
                            overwrite: job.overwrite,
                        }
                    }
                    Err(e) => {
                        log::warn!("save {}: {e}", job.dest.display());
                        Done::Failed(e.to_string())
                    }
                };
                if done_tx.send(done).is_err() {
                    return;
                }
                waker();
            }
        });
        Saver {
            tx,
            rx,
            pending: Vec::new(),
        }
    }

    /// The path `s` would write for `source` in `format`, reserving it so a
    /// second `s` before the first finishes lands on `-v2`.
    pub fn reserve_versioned(&mut self, source: &Path, format: Format) -> PathBuf {
        let dest = dlv_doc::naming::next_versioned_for(source, format.ext(), &self.pending);
        self.pending.push(dest.clone());
        dest
    }

    /// The path `s` *would* write, without reserving it — for the export
    /// dialog's preview line, which must not consume a version number every
    /// time an arrow key is pressed.
    pub fn peek_versioned(&self, source: &Path, format: Format) -> PathBuf {
        dlv_doc::naming::next_versioned_for(source, format.ext(), &self.pending)
    }

    pub fn submit(&mut self, job: Job) {
        if self.tx.send(job).is_err() {
            log::warn!("the save worker is gone");
        }
    }

    /// Drain finished jobs.
    pub fn poll(&mut self) -> Vec<Done> {
        let mut out = Vec::new();
        while let Ok(done) = self.rx.try_recv() {
            if let Done::Ok { dest, .. } = &done {
                self.pending.retain(|p| p != dest);
            } else {
                // A failure releases *a* reservation; which one no longer
                // matters, because the file it named was never created.
                self.pending.pop();
            }
            out.push(done);
        }
        out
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
            bytes: 4096,
            millis: 12,
            overwrite: false,
        };
        assert_eq!(done.message(), "Saved shot-v1.png · 4 kB · 12 ms");
        assert!(!done.is_error());
        let done = Done::Ok {
            dest: PathBuf::from("/tmp/shot.png"),
            bytes: 4096,
            millis: 12,
            overwrite: true,
        };
        assert!(done.message().starts_with("Overwrote shot.png"));
        assert!(Done::Failed("no disk".into()).is_error());
    }

    /// Two saves in a row, before either finishes, must not both be `-v1`.
    #[test]
    fn reservations_stop_two_saves_colliding() {
        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("shot.png");
        let mut saver = Saver::new(Arc::new(|| {}));
        let first = saver.reserve_versioned(&source, Format::Png);
        let second = saver.reserve_versioned(&source, Format::Png);
        assert_eq!(first, dir.path().join("shot-v1.png"));
        assert_eq!(second, dir.path().join("shot-v2.png"));
        // Peeking does not consume one.
        assert_eq!(saver.peek_versioned(&source, Format::Png), dir.path().join("shot-v3.png"));
        assert_eq!(saver.peek_versioned(&source, Format::Png), dir.path().join("shot-v3.png"));
    }

    /// The end-to-end path: a real job, through the real worker, onto disk.
    #[test]
    fn a_job_lands_on_disk_and_reports_its_size() {
        use dlv_doc::edit::{AnnotOp, Rect, Style};

        let dir = tempfile::tempdir().expect("tempdir");
        let source = dir.path().join("shot.png");
        let mut saver = Saver::new(Arc::new(|| {}));
        let dest = saver.reserve_versioned(&source, Format::Png);

        let mut edit = EditDoc::default();
        edit.annots.push(AnnotOp::Rect {
            rect: Rect { x0: 4.0, y0: 4.0, x1: 28.0, y1: 20.0 },
            style: Style::default(),
        });
        saver.submit(Job {
            dest: dest.clone(),
            format: Format::Png,
            frame: Arc::new(Frame {
                width: 32,
                height: 24,
                rgba: [90u8, 90, 90, 255].repeat(32 * 24),
                orientation: dlv_doc::Orientation::Normal,
                kind: dlv_doc::DocKind::Still,
            }),
            edit,
            overwrite: false,
        });

        // The worker is a thread; wait for it the way the event loop does not
        // have to (it gets a wakeup).
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        let mut results = Vec::new();
        while results.is_empty() && Instant::now() < deadline {
            results = saver.poll();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(results.len(), 1);
        assert!(!results[0].is_error(), "{}", results[0].message());
        assert!(dest.exists());
        // The reservation was released, so the next save is -v2 and not -v3.
        assert_eq!(
            saver.peek_versioned(&source, Format::Png),
            dir.path().join("shot-v2.png")
        );

        let img = image::open(&dest).expect("decode").to_rgba8();
        assert_eq!(img.dimensions(), (32, 24));
        // The box is on the edge and not in the middle.
        assert_ne!(img.get_pixel(16, 4).0, [90, 90, 90, 255]);
        assert_eq!(img.get_pixel(16, 12).0, [90, 90, 90, 255]);
    }
}
