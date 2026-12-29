//! Headless work over many files at once — the four `delightviewer` modes
//! that never open a window: `--export`, `--paste-look`, `--clear-edits` and
//! `--has-edits`.
//!
//! They exist for the file manager. A selection of forty photographs is not
//! forty windows, and the edits a picture was given are kept beside the
//! viewer (`store.rs`), not beside the picture, so nothing but the viewer
//! knows they are there. Everything here goes through the same public calls
//! the app makes — the store's entries and look, `rawdev::decode`, the bake —
//! so a picture exported here is the picture `s` would have written from the
//! window, and whatever the bake learns next comes through without this
//! module naming it.
//!
//! **The line protocol.** One line per file on stdout as it finishes, fields
//! separated by tabs:
//!
//! ```text
//! ok\t<source>\t<output, or empty>
//! skip\t<source>\t<reason>
//! fail\t<source>\t<reason>
//! ```
//!
//! then one summary sentence on stderr. The exit status is 0 when nothing
//! failed, 1 when a file failed or the run could not start (no look copied, an
//! output folder that cannot be made), and 2 for a command line that makes no
//! sense. `--has-edits` is the one mode that does not speak it: it is a
//! question, and its answer is the paths that have an edit, one per line.
//!
//! **Never over anything.** An export goes to the versioned name `s` uses
//! (`naming::next_versioned`) — beside the source, or in `--out` against the
//! names already there — and asks once more, the moment before the rename that
//! makes it real, whether that name has been taken since; if it has, it takes
//! the next one. Names a run has handed out are reserved for the rest of the
//! run, so `IMG_1.CR2` and `IMG_1.JPG` exported together land on `-v1` and
//! `-v2` rather than one on the other.
//!
//! **A few at a time.** A developed eighteen-megapixel RAW holds about
//! 220 MB while it bakes, so exports run on at most `min(4, cores / 2)`
//! threads. The other three modes read at most 160 KiB and write a small JSON
//! file per picture, and run one file after another.
//!
//! **An entry is put back the way the window puts it back.** It says what it
//! was made on — a RAW's develop or a finished picture, and at what size
//! (`store::StoredEdit::apply_for`) — and an export whose pixels differ gets
//! only what still means the same thing on them: a grade made on the
//! developed RAW is not put on its camera preview when the RAW cannot be
//! developed here, nor a crop or annotations on a picture of another size.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::classify::{classify, DocKind};
use crate::edit::EditDoc;
use crate::save::{self, Format, Source};
use crate::store::{Fingerprint, SourceKind, Store, StoredEdit, StoredLook};
use crate::DocError;

/// The flags that make a launch a batch run. Each one is the first argument
/// or nothing: the viewer's own parse sends any of them found later back with
/// a usage error rather than guessing which program was meant.
pub const MODES: &[&str] = &["--export", "--paste-look", "--clear-edits", "--has-edits"];

/// How many times an export takes the next name when the one it was given
/// turned up on disk before it could be written. Anything that keeps
/// creating our names faster than we can take them is not a race.
const NAME_TRIES: usize = 8;

// ── The command line ───────────────────────────────────────────────────────

/// Which batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mode {
    /// Bake each still's stored edit into a JPEG; a RAW is developed whether
    /// or not it has one.
    Export {
        /// Where the JPEGs go. `None` is beside each source.
        out: Option<PathBuf>,
        /// libjpeg quality, 1–100.
        quality: u8,
    },
    /// The copied look into each still's entry, over its grade and finish.
    PasteLook,
    /// Each file's entry, gone.
    ClearEdits,
    /// Which of the files have an entry.
    HasEdits,
}

/// A whole batch command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub mode: Mode,
    pub files: Vec<PathBuf>,
}

/// What a batch command line asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    Run(Request),
    /// `--help` somewhere in it: print the usage and do nothing else.
    Help,
}

/// Is `arg` one of [`MODES`]?
pub fn is_mode(arg: &str) -> bool {
    MODES.contains(&arg)
}

/// Parse a batch command line: the arguments after the program name, the
/// first of them one of [`MODES`]. `Err` is a usage error, in a sentence.
///
/// Options may sit anywhere among the files, and `--` ends them, so a file
/// whose name starts with a hyphen can still be named.
pub fn parse<I>(args: I) -> Result<Parsed, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut args = args.into_iter();
    let first = args.next().unwrap_or_default();
    let mut mode = match first.to_str() {
        Some("--export") => Mode::Export {
            out: None,
            quality: save::JPEG_DEFAULT_QUALITY,
        },
        Some("--paste-look") => Mode::PasteLook,
        Some("--clear-edits") => Mode::ClearEdits,
        Some("--has-edits") => Mode::HasEdits,
        _ => return Err(format!("{} is not a batch mode", first.to_string_lossy())),
    };
    let name = first.to_string_lossy().into_owned();
    let mut files = Vec::new();
    let mut only_files = false;
    while let Some(arg) = args.next() {
        if only_files {
            files.push(PathBuf::from(arg));
            continue;
        }
        match arg.to_str() {
            Some("--") => only_files = true,
            Some("-h") | Some("--help") => return Ok(Parsed::Help),
            Some(flag @ ("--out" | "--quality")) => {
                let Mode::Export { out, quality } = &mut mode else {
                    return Err(format!("{flag} only goes with --export"));
                };
                let Some(value) = args.next() else {
                    return Err(format!("{flag} needs a value"));
                };
                if flag == "--out" {
                    if out.is_some() {
                        return Err("--out is given twice".to_string());
                    }
                    *out = Some(PathBuf::from(value));
                } else {
                    *quality = value
                        .to_str()
                        .and_then(|v| v.parse::<u8>().ok())
                        .filter(|q| (1..=100).contains(q))
                        .ok_or_else(|| {
                            format!(
                                "--quality is a whole number from 1 to 100, not {}",
                                value.to_string_lossy()
                            )
                        })?;
                }
            }
            Some(s) if is_mode(s) => return Err(format!("{s} and {name} are two different runs")),
            Some(s) if s.starts_with('-') && s.len() > 1 => {
                return Err(format!("unknown option {s} for {name}"));
            }
            _ => files.push(PathBuf::from(arg)),
        }
    }
    if files.is_empty() {
        return Err(format!("{name} needs at least one file"));
    }
    Ok(Parsed::Run(Request { mode, files }))
}

// ── What happened to each file ─────────────────────────────────────────────

/// One file's ending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Done; with the file written, for an export.
    Ok(Option<PathBuf>),
    /// Nothing to do here, and nothing wrong: the reason why.
    Skip(String),
    /// Something went wrong: what.
    Fail(String),
}

/// One file and its ending — one protocol line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub source: PathBuf,
    pub outcome: Outcome,
}

impl Line {
    /// The protocol line, without its newline.
    pub fn protocol(&self) -> String {
        let source = one_line(&self.source.to_string_lossy());
        match &self.outcome {
            Outcome::Ok(out) => format!(
                "ok\t{source}\t{}",
                out.as_ref()
                    .map(|p| one_line(&p.to_string_lossy()))
                    .unwrap_or_default()
            ),
            Outcome::Skip(why) => format!("skip\t{source}\t{}", one_line(why)),
            Outcome::Fail(why) => format!("fail\t{source}\t{}", one_line(why)),
        }
    }

    /// What `mode` prints for this line: the protocol line, or — for
    /// `--has-edits` — the path alone when it has an edit and nothing when it
    /// does not.
    pub fn render(&self, mode: &Mode) -> Option<String> {
        match (mode, &self.outcome) {
            (Mode::HasEdits, Outcome::Ok(_)) => Some(one_line(&self.source.to_string_lossy())),
            (Mode::HasEdits, _) => None,
            _ => Some(self.protocol()),
        }
    }
}

/// A tab or a newline in a field would be a field or a line of its own.
fn one_line(text: &str) -> String {
    text.replace(['\t', '\n', '\r'], " ")
}

/// How a run went, counted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Summary {
    pub ok: usize,
    pub skipped: usize,
    pub failed: usize,
}

impl Summary {
    fn count(&mut self, outcome: &Outcome) {
        match outcome {
            Outcome::Ok(_) => self.ok += 1,
            Outcome::Skip(_) => self.skipped += 1,
            Outcome::Fail(_) => self.failed += 1,
        }
    }

    /// 0 when nothing failed, 1 when something did.
    pub fn exit_code(&self) -> i32 {
        i32::from(self.failed > 0)
    }

    /// The stderr summary: `exported 12 of 13 files, 1 skipped`.
    pub fn sentence(&self, mode: &Mode) -> String {
        let verb = match mode {
            Mode::Export { .. } => "exported",
            Mode::PasteLook => "pasted the look onto",
            Mode::ClearEdits => "cleared the edits of",
            Mode::HasEdits => "found edits on",
        };
        let total = self.ok + self.skipped + self.failed;
        let files = if total == 1 { "file" } else { "files" };
        let mut s = format!("{verb} {} of {total} {files}", self.ok);
        if self.skipped > 0 {
            s.push_str(&format!(", {} skipped", self.skipped));
        }
        if self.failed > 0 {
            s.push_str(&format!(", {} failed", self.failed));
        }
        s
    }
}

// ── The run ────────────────────────────────────────────────────────────────

/// How many exports run at once: half the cores, at most four, at least one.
pub fn export_threads() -> usize {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2);
    (cores / 2).clamp(1, 4)
}

/// Run `request` against `store`, handing each file's [`Line`] to `emit` as
/// it finishes — from whichever thread finished it. `Err` is a run that
/// could not start, in a sentence, before any file was touched.
pub fn run(
    request: &Request,
    store: &Store,
    emit: &(dyn Fn(&Line) + Sync),
) -> Result<Summary, String> {
    let threads = match &request.mode {
        Mode::Export { out, .. } => {
            if let Some(dir) = out {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("cannot make the output folder {}: {e}", dir.display()))?;
            }
            export_threads()
        }
        _ => 1,
    };
    let look = match request.mode {
        Mode::PasteLook => Some(store.load_look().ok_or_else(|| {
            "no look has been copied (Ctrl+Shift+c in the viewer copies one)".to_string()
        })?),
        _ => None,
    };
    let claimed = Mutex::new(Vec::new());
    let next = AtomicUsize::new(0);
    let summary = Mutex::new(Summary::default());
    let each = |source: &PathBuf| {
        // A panic in a decoder is that file's failure, not the run's: the
        // files after it are still somebody's photographs.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            one(&request.mode, source, store, look.as_ref(), &claimed)
        }))
        .unwrap_or_else(|_| Outcome::Fail("the file could not be read".to_string()));
        let line = Line {
            source: source.clone(),
            outcome,
        };
        lock(&summary).count(&line.outcome);
        emit(&line);
    };
    let work = || {
        while let Some(source) = request.files.get(next.fetch_add(1, Ordering::Relaxed)) {
            each(source);
        }
    };
    if threads <= 1 {
        work();
    } else {
        std::thread::scope(|scope| {
            for _ in 0..threads.min(request.files.len()) {
                scope.spawn(work);
            }
        });
    }
    let summary = summary.into_inner().unwrap_or_else(|e| e.into_inner());
    Ok(summary)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One file, whichever mode.
fn one(
    mode: &Mode,
    source: &Path,
    store: &Store,
    look: Option<&StoredLook>,
    claimed: &Mutex<Vec<PathBuf>>,
) -> Outcome {
    // Folders are named, not walked: what is in one is the caller's to say.
    match std::fs::metadata(source) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Outcome::Fail("no such file".to_string());
        }
        Err(e) => return Outcome::Fail(e.to_string()),
        Ok(m) if m.is_dir() => return Outcome::Skip("a folder".to_string()),
        Ok(m) if !m.is_file() => return Outcome::Skip("not a regular file".to_string()),
        Ok(_) => {}
    }
    match mode {
        Mode::Export { out, quality } => export(source, store, out.as_deref(), *quality, claimed),
        Mode::PasteLook => match look {
            Some(look) => paste_look(source, store, look),
            None => Outcome::Fail("no look has been copied".to_string()),
        },
        Mode::ClearEdits => clear(source, store),
        Mode::HasEdits => match edit_of(source, store) {
            Some(_) => Outcome::Ok(None),
            None => Outcome::Skip("no stored edit".to_string()),
        },
    }
}

/// The entry that changes something, if there is one. A neutral entry is one
/// the app would have removed, and is no edit.
fn edit_of(source: &Path, store: &Store) -> Option<StoredEdit> {
    store.load(source).filter(|e| !e.is_neutral())
}

/// `None` for a still, the reason for anything else. A clip, a page or an
/// animation has an entry too, but only a still's is exported or given a
/// pasted look here.
fn not_a_still(source: &Path) -> Option<String> {
    match classify(source) {
        Ok(DocKind::Still) => None,
        // A file that cannot be read says why; one that reads as nothing the
        // viewer opens — or as something only ffmpeg could say — is simply
        // not a still.
        Err(DocError::Io(e)) => Some(format!("not a still: {e}")),
        Ok(_) | Err(_) => Some("not a still".to_string()),
    }
}

fn paste_look(source: &Path, store: &Store, look: &StoredLook) -> Outcome {
    if let Some(why) = not_a_still(source) {
        return Outcome::Skip(why);
    }
    // Only the look changes: the crop, the turn and anything else the entry
    // keeps about the frame are this picture's own, and stay.
    let edit = StoredEdit {
        grade: look.grade,
        finish: look.finish,
        ..store.load(source).unwrap_or_default()
    };
    let written = if edit.is_neutral() {
        store.remove(source)
    } else {
        store.save(source, &edit)
    };
    match written {
        Ok(()) => Outcome::Ok(None),
        Err(e) => Outcome::Fail(e.to_string()),
    }
}

fn clear(source: &Path, store: &Store) -> Outcome {
    let fp = match Fingerprint::of(source) {
        Ok(fp) => fp,
        Err(e) => return Outcome::Fail(e.to_string()),
    };
    if store.load_entry(fp).is_none() {
        return Outcome::Skip("no stored edit".to_string());
    }
    match store.remove_fp(fp) {
        Ok(()) => Outcome::Ok(None),
        Err(e) => Outcome::Fail(e.to_string()),
    }
}

/// The pixels to bake and how: the developed camera data, or a decode.
enum Pixels {
    Raw(crate::rawdev::RawImage),
    Still(crate::Still),
}

fn export(
    source: &Path,
    store: &Store,
    out: Option<&Path>,
    quality: u8,
    claimed: &Mutex<Vec<PathBuf>>,
) -> Outcome {
    if let Some(why) = not_a_still(source) {
        return Outcome::Skip(why);
    }
    let stored = edit_of(source, store);
    // A RAW is worth exporting with no edit at all — developing it is the
    // edit — so it is developed first, the way edit mode develops it. One
    // that cannot be (another maker, a CR3, an sRAW, a damaged file) falls
    // back to its camera preview like any other still, as edit mode does:
    // exported when it was given an edit there, and otherwise not.
    let mut pixels = None;
    if crate::raw::is_raw_extension(source) {
        match crate::rawdev::decode(source) {
            Ok(raw) => pixels = Some(Pixels::Raw(raw)),
            Err(e) if stored.is_none() => {
                return match e {
                    DocError::Refused(_) => {
                        Outcome::Skip("a RAW that cannot be developed, with no stored edit".into())
                    }
                    e => Outcome::Fail(e.to_string()),
                };
            }
            Err(_) => {}
        }
    }
    let pixels = match pixels {
        Some(p) => p,
        None if stored.is_none() => return Outcome::Skip("nothing to export".to_string()),
        None => match crate::decode_still(source) {
            Ok(still) => Pixels::Still(still),
            Err(e) => return Outcome::Fail(e.to_string()),
        },
    };
    let (source_kind, size) = match &pixels {
        Pixels::Raw(raw) => (
            SourceKind::Raw,
            raw.orientation.apply_to_size(raw.width, raw.height),
        ),
        Pixels::Still(still) => (
            SourceKind::Srgb,
            still.orientation.apply_to_size(still.width, still.height),
        ),
    };
    let mut doc = EditDoc::default();
    if let Some(edit) = &stored {
        let withheld = edit.apply_for(&mut doc, source_kind, size);
        // A picture exported only for its edit, with none of the edit left
        // that fits it, would be the file again under a new name. A RAW's
        // develop is worth having on its own, as it is with no entry at all.
        if source_kind == SourceKind::Srgb && withheld.any() && doc.is_clean() {
            return Outcome::Skip(match (withheld.look, edit.source) {
                (true, Some(SourceKind::Raw)) => {
                    "its edits were made on the RAW, which cannot be developed here".to_string()
                }
                (true, _) => "its edits were made through another front end".to_string(),
                (false, _) => "its edits were made on a picture of another size".to_string(),
            });
        }
    }
    let baked = match &pixels {
        Pixels::Raw(raw) => save::bake_source(
            raw.width,
            raw.height,
            Source::Raw(raw),
            raw.orientation,
            &doc,
        ),
        Pixels::Still(still) => save::bake_source(
            still.width,
            still.height,
            Source::Srgb(&still.rgba),
            still.orientation,
            &doc,
        ),
    };
    // The source's buffers are not needed past the bake; on a RAW that is
    // most of the 220 MB, given back before the encode rather than after it.
    drop(pixels);
    let baked = match baked {
        Ok(b) => b,
        Err(e) => return Outcome::Fail(e.to_string()),
    };
    let format = Format::Jpeg(quality);
    for _ in 0..NAME_TRIES {
        let dest = {
            let mut claimed = lock(claimed);
            let dest = match out {
                Some(dir) => {
                    let stem = source
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("untitled");
                    crate::naming::next_versioned(dir, stem, format.ext(), &claimed)
                }
                None => crate::naming::next_versioned_for(source, format.ext(), &claimed),
            };
            claimed.push(dest.clone());
            dest
        };
        // Asked by the writer after the encode and before the rename: a name
        // taken in the meantime — by someone else's save — is left alone.
        let taken = || dest.exists();
        match save::write_cancellable_with_exif(&dest, &baked, format, source, &taken) {
            Ok(_) => return Outcome::Ok(Some(dest)),
            Err(DocError::Canceled) => continue,
            Err(e) => return Outcome::Fail(e.to_string()),
        }
    }
    Outcome::Fail("every name it tried was taken while it was writing".to_string())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::edit::{Point, Rect};
    use crate::grade::GradeParams;
    use crate::still::Orientation;

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn request(mode: Mode, files: &[&Path]) -> Request {
        Request {
            mode,
            files: files.iter().map(|p| p.to_path_buf()).collect(),
        }
    }

    fn export_mode(out: Option<&Path>) -> Mode {
        Mode::Export {
            out: out.map(Path::to_path_buf),
            quality: save::JPEG_DEFAULT_QUALITY,
        }
    }

    /// Run and collect: the lines in the order they finished, and the count.
    fn go(req: &Request, store: &Store) -> (Vec<Line>, Summary) {
        let lines = Mutex::new(Vec::new());
        let summary = run(req, store, &|l| lock(&lines).push(l.clone())).unwrap();
        (lines.into_inner().unwrap(), summary)
    }

    fn brighter() -> StoredEdit {
        StoredEdit {
            grade: GradeParams {
                exposure: 1.0,
                ..GradeParams::default()
            },
            ..StoredEdit::default()
        }
    }

    fn mean(path: &Path) -> f64 {
        let img = image::open(path).unwrap().to_rgb8();
        let n = img.as_raw().len() as f64;
        img.as_raw().iter().map(|&v| v as f64).sum::<f64>() / n
    }

    #[test]
    fn a_batch_command_line_parses() {
        let run = |args: &[&str]| parse(os(args));
        assert_eq!(
            run(&[
                "--export",
                "a.jpg",
                "--out",
                "x",
                "b.CR2",
                "--quality",
                "75"
            ]),
            Ok(Parsed::Run(Request {
                mode: Mode::Export {
                    out: Some(PathBuf::from("x")),
                    quality: 75,
                },
                files: vec![PathBuf::from("a.jpg"), PathBuf::from("b.CR2")],
            }))
        );
        assert_eq!(
            run(&["--export", "a.jpg"]),
            Ok(Parsed::Run(request(
                export_mode(None),
                &[Path::new("a.jpg")]
            )))
        );
        for (flag, mode) in [
            ("--paste-look", Mode::PasteLook),
            ("--clear-edits", Mode::ClearEdits),
            ("--has-edits", Mode::HasEdits),
        ] {
            assert_eq!(
                run(&[flag, "a", "b"]),
                Ok(Parsed::Run(request(
                    mode,
                    &[Path::new("a"), Path::new("b")]
                )))
            );
        }
        // `--` ends the options; `-` is a file name like any other.
        assert_eq!(
            run(&["--clear-edits", "--", "--odd.jpg", "-"]),
            Ok(Parsed::Run(request(
                Mode::ClearEdits,
                &[Path::new("--odd.jpg"), Path::new("-")]
            )))
        );
        assert_eq!(run(&["--export", "a", "--help"]), Ok(Parsed::Help));

        for bad in [
            &["--export"][..],
            &["--export", "--out", "x"],
            &["--export", "a", "--out"],
            &["--export", "a", "--out", "x", "--out", "y"],
            &["--export", "a", "--quality", "0"],
            &["--export", "a", "--quality", "101"],
            &["--export", "a", "--quality", "high"],
            &["--paste-look", "a", "--out", "x"],
            &["--has-edits", "a", "--quality", "80"],
            &["--clear-edits", "a", "--export"],
            &["--clear-edits", "a", "--edit"],
            &["--has-edits"],
            &["--edit", "a"],
        ] {
            assert!(run(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_line_says_what_happened_on_one_line() {
        let ok = Line {
            source: PathBuf::from("/p/a.CR2"),
            outcome: Outcome::Ok(Some(PathBuf::from("/p/a-v1.jpg"))),
        };
        assert_eq!(ok.protocol(), "ok\t/p/a.CR2\t/p/a-v1.jpg");
        let bare = Line {
            outcome: Outcome::Ok(None),
            ..ok.clone()
        };
        assert_eq!(bare.protocol(), "ok\t/p/a.CR2\t");
        let skip = Line {
            source: PathBuf::from("/p/tab\there"),
            outcome: Outcome::Skip("two\nlines".to_string()),
        };
        assert_eq!(skip.protocol(), "skip\t/p/tab here\ttwo lines");
        let fail = Line {
            outcome: Outcome::Fail("no such file".to_string()),
            ..ok.clone()
        };
        assert_eq!(fail.protocol(), "fail\t/p/a.CR2\tno such file");

        assert_eq!(bare.render(&Mode::HasEdits).as_deref(), Some("/p/a.CR2"));
        assert_eq!(skip.render(&Mode::HasEdits), None);
        assert_eq!(skip.render(&Mode::ClearEdits), Some(skip.protocol()));

        let s = Summary {
            ok: 12,
            skipped: 1,
            failed: 0,
        };
        assert_eq!(
            s.sentence(&export_mode(None)),
            "exported 12 of 13 files, 1 skipped"
        );
        assert_eq!(s.exit_code(), 0);
        let f = Summary {
            ok: 0,
            skipped: 0,
            failed: 1,
        };
        assert_eq!(
            f.sentence(&Mode::ClearEdits),
            "cleared the edits of 0 of 1 file, 1 failed"
        );
        assert_eq!(f.exit_code(), 1);
        assert!((1..=4).contains(&export_threads()));
    }

    /// The whole of an export: the stored look in the pixels, the camera's
    /// EXIF in the file, the name `s` would have picked, and the source as
    /// it was. A second run next to the source takes the next version.
    #[test]
    fn a_still_with_an_edit_exports_to_a_versioned_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        let pics = dir.path().join("pics");
        std::fs::create_dir_all(&pics).unwrap();
        let source = pics.join("camera.jpg");
        let bytes = crate::exifcarry::tests::camera_jpeg(40, 30);
        std::fs::write(&source, &bytes).unwrap();
        store.save(&source, &brighter()).unwrap();

        let out = dir.path().join("out/nested");
        let (lines, summary) = go(&request(export_mode(Some(&out)), &[&source]), &store);
        let dest = out.join("camera-v1.jpg");
        assert_eq!(
            lines,
            vec![Line {
                source: source.clone(),
                outcome: Outcome::Ok(Some(dest.clone())),
            }]
        );
        assert_eq!(
            summary,
            Summary {
                ok: 1,
                skipped: 0,
                failed: 0
            }
        );
        assert!(
            mean(&dest) > mean(&source) + 20.0,
            "the look is in the pixels"
        );
        let exif = exif::Reader::new()
            .read_from_container(&mut std::io::BufReader::new(
                std::fs::File::open(&dest).unwrap(),
            ))
            .unwrap();
        assert!(
            exif.get_field(exif::Tag::Make, exif::In::PRIMARY).is_some(),
            "EXIF carried"
        );
        assert_eq!(
            std::fs::read(&source).unwrap(),
            bytes,
            "the source is untouched"
        );
        assert_eq!(store.load(&source), Some(brighter()), "and so is its entry");

        // Beside the source, twice: -v1, then -v2, and the first left alone.
        let beside = request(export_mode(None), &[&source]);
        go(&beside, &store);
        let v1 = std::fs::read(pics.join("camera-v1.jpg")).unwrap();
        let (lines, _) = go(&beside, &store);
        assert_eq!(
            lines[0].outcome,
            Outcome::Ok(Some(pics.join("camera-v2.jpg")))
        );
        assert_eq!(std::fs::read(pics.join("camera-v1.jpg")).unwrap(), v1);

        // A crop in the entry is the crop of the file.
        let cropped = StoredEdit {
            crop: Some(Rect::from_corners(
                Point::new(0.0, 0.0),
                Point::new(20.0, 10.0),
            )),
            ..brighter()
        };
        store.save(&source, &cropped).unwrap();
        let (lines, _) = go(&request(export_mode(Some(&out)), &[&source]), &store);
        let Outcome::Ok(Some(v2)) = &lines[0].outcome else {
            panic!("{lines:?}");
        };
        assert_eq!(v2, &out.join("camera-v2.jpg"));
        assert_eq!(image::open(v2).unwrap().to_rgb8().dimensions(), (20, 10));
    }

    /// An entry goes on the pixels the way the window puts it back: a grade
    /// made on a RAW's develop does not go on pixels that are not that
    /// develop, and a crop made at another size does not go on this one —
    /// the rest of the entry does, and an entry with nothing left that fits
    /// is nothing to export.
    #[test]
    fn an_export_puts_back_only_what_fits_its_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        // No orientation tag: the file's own size is the display size.
        let source = dir.path().join("plain.png");
        image::RgbaImage::from_pixel(40, 30, image::Rgba([110, 110, 110, 255]))
            .save(&source)
            .unwrap();
        let out = dir.path().join("out");
        let export = |edit: StoredEdit| {
            store.save(&source, &edit).unwrap();
            let (lines, _) = go(&request(export_mode(Some(&out)), &[&source]), &store);
            lines[0].outcome.clone()
        };

        // Made on the RAW, and only a grade: nothing here takes it.
        assert_eq!(
            export(brighter().on(SourceKind::Raw, Some((40, 30)))),
            Outcome::Skip("its edits were made on the RAW, which cannot be developed here".into())
        );
        // With a turn as well: the turn is exported, the grade is not.
        let turned = StoredEdit {
            orient: Orientation::Rotate90,
            ..brighter()
        };
        let Outcome::Ok(Some(dest)) = export(turned.on(SourceKind::Raw, Some((40, 30)))) else {
            panic!("the turn is worth exporting");
        };
        assert_eq!(image::open(&dest).unwrap().to_rgb8().dimensions(), (30, 40));
        assert!((mean(&dest) - mean(&source)).abs() < 8.0, "no grade");

        // Made on these pixels at another size: the look, not the crop.
        let cropped = StoredEdit {
            crop: Some(Rect::from_corners(
                Point::new(0.0, 0.0),
                Point::new(20.0, 10.0),
            )),
            ..brighter()
        };
        let Outcome::Ok(Some(dest)) = export(cropped.clone().on(SourceKind::Srgb, Some((80, 60))))
        else {
            panic!("the look is worth exporting");
        };
        assert_eq!(image::open(&dest).unwrap().to_rgb8().dimensions(), (40, 30));
        assert!(mean(&dest) > mean(&source) + 20.0, "the grade");
        // …and at the right size, the crop too.
        let Outcome::Ok(Some(dest)) = export(cropped.clone().on(SourceKind::Srgb, Some((40, 30))))
        else {
            panic!("all of it");
        };
        assert_eq!(image::open(&dest).unwrap().to_rgb8().dimensions(), (20, 10));
        // Only a crop, made at another size: nothing to export.
        let only_crop = StoredEdit {
            crop: cropped.crop,
            ..StoredEdit::default()
        };
        assert_eq!(
            export(only_crop.on(SourceKind::Srgb, Some((80, 60)))),
            Outcome::Skip("its edits were made on a picture of another size".into())
        );
    }

    /// An export is always a JPEG under the versioned name, so it can never
    /// be named as a RAW — not even beside one, and not from a stem that
    /// carries a RAW's extension inside it.
    #[test]
    fn an_export_is_never_named_as_a_raw() {
        let ext = Format::Jpeg(save::JPEG_DEFAULT_QUALITY).ext();
        for source in ["/p/IMG_1.CR2", "/p/IMG_1.nef", "/p/odd.cr2.dng", "/p/noext"] {
            let beside = crate::naming::next_versioned_for(Path::new(source), ext, &[]);
            assert!(
                !crate::raw::is_raw_extension(&beside),
                "{}",
                beside.display()
            );
            let stem = Path::new(source)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap();
            let into = crate::naming::next_versioned(Path::new("/out"), stem, ext, &[]);
            assert!(!crate::raw::is_raw_extension(&into), "{}", into.display());
        }
    }

    /// Two sources with one stem, exported into one folder together, take a
    /// version each rather than the same one.
    #[test]
    fn one_run_never_hands_out_a_name_twice() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        let out = dir.path().join("out");
        let mut sources = Vec::new();
        for sub in ["a", "b", "c", "d", "e"] {
            let d = dir.path().join(sub);
            std::fs::create_dir_all(&d).unwrap();
            let p = d.join("same.png");
            image::RgbaImage::from_pixel(8, 8, image::Rgba([sub.as_bytes()[0], 9, 9, 255]))
                .save(&p)
                .unwrap();
            store.save(&p, &brighter()).unwrap();
            sources.push(p);
        }
        let refs: Vec<&Path> = sources.iter().map(PathBuf::as_path).collect();
        let (lines, summary) = go(&request(export_mode(Some(&out)), &refs), &store);
        assert_eq!(summary.ok, 5, "{lines:?}");
        let mut names: Vec<String> = std::fs::read_dir(&out)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "same-v1.jpg",
                "same-v2.jpg",
                "same-v3.jpg",
                "same-v4.jpg",
                "same-v5.jpg"
            ]
        );
    }

    #[test]
    fn an_export_skips_what_has_nothing_to_export() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        let plain = dir.path().join("plain.jpg");
        std::fs::write(&plain, crate::exifcarry::tests::camera_jpeg(8, 8)).unwrap();
        let neutral = dir.path().join("neutral.png");
        image::RgbaImage::from_pixel(4, 4, image::Rgba([1, 2, 3, 255]))
            .save(&neutral)
            .unwrap();
        // An entry that changes nothing is no edit.
        store
            .save(
                &neutral,
                &StoredEdit {
                    orient: Orientation::Normal,
                    ..StoredEdit::default()
                },
            )
            .unwrap();
        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "not a picture at all, just words").unwrap();
        let folder = dir.path().join("folder");
        std::fs::create_dir_all(&folder).unwrap();
        // A RAW-named file that is no CR2 and was never edited.
        let nef = dir.path().join("camera.nef");
        std::fs::write(&nef, crate::exifcarry::tests::camera_tiff()).unwrap();
        let missing = dir.path().join("gone.jpg");

        let files = [&plain, &neutral, &text, &folder, &nef, &missing];
        let refs: Vec<&Path> = files.iter().map(|p| p.as_path()).collect();
        let req = request(export_mode(None), &refs);
        let (mut lines, summary) = go(&req, &store);
        lines.sort_by_key(|l| refs.iter().position(|p| *p == l.source));
        let outcomes: Vec<_> = lines.iter().map(|l| l.outcome.clone()).collect();
        assert_eq!(
            outcomes,
            vec![
                Outcome::Skip("nothing to export".into()),
                Outcome::Skip("nothing to export".into()),
                Outcome::Skip("not a still".into()),
                Outcome::Skip("a folder".into()),
                Outcome::Skip("a RAW that cannot be developed, with no stored edit".into()),
                Outcome::Fail("no such file".into()),
            ]
        );
        assert_eq!(
            summary,
            Summary {
                ok: 0,
                skipped: 5,
                failed: 1
            }
        );
        assert_eq!(summary.exit_code(), 1);
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left.len(), 6, "nothing written: {left:?}");
    }

    /// The look goes over the grade and the finish and nowhere else: the
    /// picture's own crop and turn stay, and a picture with no entry gets one.
    #[test]
    fn a_pasted_look_keeps_each_pictures_frame() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        for (p, v) in [(&a, 10), (&b, 20)] {
            image::RgbaImage::from_pixel(6, 6, image::Rgba([v, v, v, 255]))
                .save(p)
                .unwrap();
        }
        let framed = StoredEdit {
            grade: GradeParams {
                contrast: 1.4,
                ..GradeParams::default()
            },
            crop: Some(Rect::from_corners(
                Point::new(1.0, 1.0),
                Point::new(5.0, 4.0),
            )),
            orient: Orientation::Rotate90,
            ..StoredEdit::default()
        };
        store.save(&a, &framed).unwrap();
        let req = request(Mode::PasteLook, &[&a, &b]);

        // Nothing copied: the run does not start.
        assert!(run(&req, &store, &|_| {}).is_err());
        assert_eq!(store.load(&a), Some(framed.clone()), "and touched nothing");

        let mut look = StoredLook {
            grade: brighter().grade,
            ..StoredLook::default()
        };
        look.finish.vignette = -0.4;
        store.save_look(&look).unwrap();
        let (lines, summary) = go(&req, &store);
        assert_eq!(
            summary,
            Summary {
                ok: 2,
                skipped: 0,
                failed: 0
            },
            "{lines:?}"
        );
        let pasted = store.load(&a).unwrap();
        assert_eq!(pasted.grade, look.grade);
        assert_eq!(pasted.finish, look.finish);
        assert_eq!(pasted.crop, framed.crop, "its own crop");
        assert_eq!(pasted.orient, Orientation::Rotate90, "its own turn");
        assert_eq!(
            store.load(&b),
            Some(StoredEdit {
                grade: look.grade,
                finish: look.finish,
                ..StoredEdit::default()
            }),
            "a new entry"
        );

        // Not a still: skipped, and no entry made for it.
        let text = dir.path().join("t.txt");
        std::fs::write(&text, "words").unwrap();
        let (lines, _) = go(&request(Mode::PasteLook, &[&text]), &store);
        assert_eq!(lines[0].outcome, Outcome::Skip("not a still".into()));
        assert_eq!(store.load(&text), None);
    }

    #[test]
    fn clearing_and_asking_about_edits() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        for (p, v) in [(&a, 10), (&b, 20)] {
            image::RgbaImage::from_pixel(6, 6, image::Rgba([v, v, v, 255]))
                .save(p)
                .unwrap();
        }
        store.save(&a, &brighter()).unwrap();
        let folder = dir.path().join("f");
        std::fs::create_dir_all(&folder).unwrap();

        let (lines, summary) = go(&request(Mode::HasEdits, &[&a, &b, &folder]), &store);
        let printed: Vec<String> = lines
            .iter()
            .filter_map(|l| l.render(&Mode::HasEdits))
            .collect();
        assert_eq!(printed, vec![a.to_string_lossy().into_owned()]);
        assert_eq!(summary.exit_code(), 0);

        let (lines, summary) = go(&request(Mode::ClearEdits, &[&a, &b]), &store);
        assert_eq!(lines[0].outcome, Outcome::Ok(None));
        assert_eq!(lines[1].outcome, Outcome::Skip("no stored edit".into()));
        assert_eq!(
            summary,
            Summary {
                ok: 1,
                skipped: 1,
                failed: 0
            }
        );
        assert_eq!(store.load(&a), None);
        let (lines, _) = go(&request(Mode::HasEdits, &[&a, &b]), &store);
        assert!(lines.iter().all(|l| l.render(&Mode::HasEdits).is_none()));
    }

    /// An entry that holds only annotations is an edit: `--has-edits` names
    /// the file, and `--export` bakes the marks into the picture. A clip's
    /// entry with only a trim is an edit too, and still not a still to
    /// export.
    #[test]
    fn an_entry_of_marks_alone_is_an_edit_and_exports_with_them() {
        use crate::edit::{Annot, AnnotOp};
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        let source = dir.path().join("plain.png");
        image::RgbaImage::from_pixel(40, 30, image::Rgba([20, 20, 20, 255]))
            .save(&source)
            .unwrap();
        let marked = StoredEdit {
            annots: vec![Annot::always(AnnotOp::Highlight {
                rect: Rect::from_corners(Point::new(0.0, 0.0), Point::new(40.0, 30.0)),
                color: [255, 255, 255, 255],
                angle: 0.0,
            })],
            ..StoredEdit::default()
        }
        .on(SourceKind::Srgb, Some((40, 30)));
        store.save(&source, &marked).unwrap();
        let clip = dir.path().join("clip.mp4");
        std::fs::write(&clip, b"not really a clip").unwrap();
        let trimmed = StoredEdit {
            trim: Some((0, 1_000_000)),
            ..StoredEdit::default()
        };
        store.save(&clip, &trimmed).unwrap();

        let (lines, _) = go(&request(Mode::HasEdits, &[&source, &clip]), &store);
        let mut printed: Vec<String> = lines
            .iter()
            .filter_map(|l| l.render(&Mode::HasEdits))
            .collect();
        printed.sort();
        let mut want = vec![
            source.to_string_lossy().into_owned(),
            clip.to_string_lossy().into_owned(),
        ];
        want.sort();
        assert_eq!(printed, want);

        let out = dir.path().join("out");
        let (lines, _) = go(&request(export_mode(Some(&out)), &[&source]), &store);
        let Outcome::Ok(Some(dest)) = &lines[0].outcome else {
            panic!("{lines:?}");
        };
        assert!(
            mean(dest) > mean(&source) + 20.0,
            "the highlight is in the pixels"
        );
        let (lines, _) = go(&request(export_mode(Some(&out)), &[&clip]), &store);
        assert!(matches!(lines[0].outcome, Outcome::Skip(_)), "{lines:?}");
    }

    /// Real photographs from `DLV_RAW_DIR`: the first four CR2s there are
    /// developed and exported into a scratch folder, two of them with an
    /// edit, timed one by one.
    ///
    /// ```text
    /// DLV_RAW_DIR=… cargo test -p dlv-doc batch -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "needs DLV_RAW_DIR pointing at real CR2 files"]
    fn real_raws_export() {
        let Some(dir) = std::env::var_os("DLV_RAW_DIR").map(PathBuf::from) else {
            eprintln!("DLV_RAW_DIR is not set");
            return;
        };
        let mut raws: Vec<PathBuf> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e.eq_ignore_ascii_case("cr2")))
            .collect();
        raws.sort();
        raws.truncate(4);
        assert!(!raws.is_empty(), "no CR2 in {}", dir.display());
        let scratch = std::env::var_os("DLV_SCRATCH")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache/scratch/dlv-batch"))
            })
            .unwrap();
        let out = scratch.join("out");
        let _ = std::fs::remove_dir_all(&out);
        let store = Store::at(scratch.join("store"));
        let _ = std::fs::remove_dir_all(store.edits_dir());
        for raw in raws.iter().take(2) {
            let edit = StoredEdit {
                crop: Some(Rect::from_corners(
                    Point::new(400.0, 300.0),
                    Point::new(3400.0, 2300.0),
                )),
                ..brighter()
            };
            store.save(raw, &edit).unwrap();
        }
        let started = std::time::Instant::now();
        let req = Request {
            mode: export_mode(Some(&out)),
            files: raws.clone(),
        };
        let summary = run(&req, &store, &|l| {
            eprintln!(
                "{:>7.0} ms  {}",
                started.elapsed().as_secs_f64() * 1e3,
                l.protocol()
            );
        })
        .unwrap();
        eprintln!(
            "{} on {} threads in {:.0} ms",
            summary.sentence(&req.mode),
            export_threads().min(raws.len()),
            started.elapsed().as_secs_f64() * 1e3
        );
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.ok, raws.len());
        // Each one alone, for a per-file time without the others beside it.
        for raw in &raws {
            let t = std::time::Instant::now();
            let one = Request {
                mode: export_mode(Some(&out)),
                files: vec![raw.clone()],
            };
            let s = run(&one, &store, &|l| eprintln!("  {}", l.protocol())).unwrap();
            assert_eq!(s.ok, 1);
            eprintln!("  alone: {:.0} ms", t.elapsed().as_secs_f64() * 1e3);
        }
    }
}
