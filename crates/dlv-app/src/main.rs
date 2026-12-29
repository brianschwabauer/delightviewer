//! delightviewer — a native quick-look-style media viewer for Wayland.
//!
//! M0 is the shell plus stills, view-only (§6): open a file, letterbox it,
//! `q`/`Esc` to quit. The cold-start ordering it establishes (§4.1) is the
//! part every later milestone builds on — workers before window, placeholder
//! before pixels, real frame swapped in when it lands.

mod app;
mod chapters;
mod command;
#[cfg(test)]
mod corrupt;
mod cups;
mod dbus;
mod edit;
mod export;
mod fileops;
mod gesture;
mod graphics;
mod keymap;
mod layout;
mod mesh;
mod mpris;
mod playback;
mod print;
mod rerender;
mod state;
mod turntable;
mod ui;
mod video;
mod videoexport;

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

use winit::event_loop::EventLoop;

/// The only thing anyone sends the event loop: "a worker has something".
///
/// M1 bounded `about_to_wait` to 2 ms whenever a decode was in flight, because
/// worker results arrive on an mpsc channel rather than as winit events. With
/// playback in the picture that poll is no longer acceptable, so the workers
/// ring this bell instead and the loop goes back to a plain `Wait` (§6 M2).
#[derive(Debug, Clone, Copy)]
pub struct Wake;

/// Process start, captured as the very first thing `main` does — every §4.1
/// timing in the log is relative to it.
static START: OnceLock<Instant> = OnceLock::new();

/// Milliseconds since process start, for the cold-start log.
pub fn since_start_ms() -> f32 {
    START
        .get()
        .map(|t| t.elapsed().as_secs_f32() * 1000.0)
        .unwrap_or(0.0)
}

/// env_logger, with the userinfo taken out of every URL in every message
/// before it is written ([`dlv_doc::without_userinfo`]). The vendored player
/// logs a stream's full URL, password included, and this is the one place
/// every crate's log passes through. The format is env_logger's own.
struct Redacting(env_logger::Logger);

impl log::Log for Redacting {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        self.0.enabled(metadata)
    }

    fn log(&self, record: &log::Record) {
        if !self.0.matches(record) {
            return;
        }
        let text = record.args().to_string();
        let clean = dlv_doc::without_userinfo(&text);
        self.0.log(
            &log::Record::builder()
                .args(format_args!("{clean}"))
                .level(record.level())
                .target(record.target())
                .module_path(record.module_path())
                .file(record.file())
                .line(record.line())
                .build(),
        );
    }

    fn flush(&self) {
        self.0.flush();
    }
}

/// The process's private scratch folder, once it has been made.
static SCRATCH: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// The process's private scratch folder, made on first use: a print's render
/// and a waveform pass's peaks file go here.
///
/// It lives in `$XDG_RUNTIME_DIR` when that is a directory, else in the
/// system temp dir. It is made fresh, mode `0700`, under a name nobody else
/// can have made first: a name that is already taken is never reused, because
/// a folder another user made in `/tmp` is a folder they can read.
pub fn scratch_dir() -> Result<PathBuf, String> {
    let mut slot = SCRATCH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = slot.as_ref() {
        return Ok(dir.clone());
    }
    // Tests have no exit to clean up at, so they share one folder of their
    // own instead of leaving a new one behind on every run.
    #[cfg(test)]
    {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt};
        let dir = std::env::temp_dir().join("delightviewer-tests");
        let _ = std::fs::DirBuilder::new().mode(0o700).create(&dir);
        let ours = std::fs::metadata("/proc/self").map(|m| m.uid()).ok();
        let kept =
            std::fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && Some(m.uid()) == ours);
        if kept {
            *slot = Some(dir.clone());
            return Ok(dir);
        }
    }
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(std::env::temp_dir);
    let pid = std::process::id();
    let names = (0..100u32).map(|n| {
        let clock = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        format!("delightviewer-{pid}-{clock:08x}{n}")
    });
    let dir = create_private_dir(&base, names)
        .map_err(|e| format!("{}: {e}", base.join("delightviewer-*").display()))?;
    *slot = Some(dir.clone());
    Ok(dir)
}

/// Make the first of `names` under `base` that does not exist yet, mode
/// `0700`. The create itself is the check: a name that exists already,
/// symlink or not, fails it and the next name is tried.
fn create_private_dir(
    base: &std::path::Path,
    names: impl Iterator<Item = String>,
) -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    for name in names {
        let dir = base.join(name);
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "every name tried was taken",
    ))
}

/// Remove the scratch folder, if one was made, and whatever is still in it.
fn remove_scratch_dir() {
    let mut slot = SCRATCH.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = slot.take() {
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Install the logger, at `default` unless `RUST_LOG` says otherwise.
fn init_log(default: &str) {
    let logger =
        env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(default))
            .build();
    let level = logger.filter();
    if log::set_boxed_logger(Box::new(Redacting(logger))).is_ok() {
        log::set_max_level(level);
    }
}

const HELP: &str = "\
delightviewer — view any media file

usage:
  delightviewer <file>
  delightviewer <folder>   open its first file; the arrows walk the folder
  delightviewer <file|folder>...
                           open the first; the arrows walk just these, in
                           this order, each folder's files in its place
  delightviewer rtsp://…   watch a live stream (a camera): plays on open,
                           view-only — no seeking, no edit, and it reconnects
                           by itself when the stream drops
  delightviewer -          read an image from stdin (a screenshot pipe):
                           nothing is saved unless you save, but it is kept
                           for a day with what was drawn on it (in
                           ~/.cache/delightviewer/screenshots); s s / Ctrl+s
                           write to the screenshots folder, and Enter or
                           Ctrl+c put the result on the clipboard and quit
  delightviewer            open with nothing in it — press o for a file
  delightviewer --help | --version

batch (no window; the mode is the first argument; folders are not walked):
  delightviewer --export [--out <dir>] [--quality <1-100>] <file>...
                bake each still's stored edit into a JPEG (quality 90 unless
                told), EXIF carried, under the name s would use — <name>-vN.jpg
                beside the source, or in <dir> (made if missing) against the
                names already there. A CR2 is developed with its edit or
                without one; any other still with no edit is skipped. Nothing
                is ever written over. A few files at a time.
  delightviewer --paste-look <file>...
                the copied look (Ctrl+Shift+c) into each still's stored edit,
                over its grade and finish; its crop and turn stay
  delightviewer --clear-edits <file>...
                forget each file's stored edit
  delightviewer --has-edits <file>...
                print the path of each file that has a stored edit

  The first three print one line per file as it finishes, tab-separated:
    ok    <file>  <file written, or empty>
    skip  <file>  <reason>
    fail  <file>  <reason>
  and a summary on stderr. Exit status: 0 nothing failed, 1 something
  failed (or no look was copied), 2 a usage error. -- ends the options.

options:
  --edit        open in edit mode, ready to annotate
  --info        open with the info bar showing
  --autoplay    start playback on launch when the file is a video or audio
                (navigating to another file never autoplays)

keys:
  ?             show the full keymap
  o             open another file — the desktop's own chooser
  q, Esc        quit (Esc first puts away whatever is on top)
  f             fullscreen
  ←/→, Home/End previous / next file, first / last
  PgUp/PgDn     back / forward 10 files (a PDF: a page · a print: a layer)
  ↑/↓           volume — in edit mode, the clip's own gain; a PDF: pages
  =/-, z, 1-4   zoom, fit to window, 100% to 400%
                (0 also fits — until something is edited, when it resets)
  k, Space      play / pause · j / l shuttle · , / . frame step
                < / > skip 10 s · m mute · L loop
                (Space on a transparent still cycles the background, on a
                model the wireframe)
  [ / ]         previous / next chapter; in edit mode, the previous / next
                mark (in, out, cut edges)
  i / I         info bar (name, format, size, dates) · every detail
  w / W         a model's section plane x/y/z/off · flip the cut
  y / Y         copy image / copy path
  d / u         trash / undo · D delete permanently
                (Del and Ctrl+Del do the same two things)
  r / R         rename · rename from scratch (keeps the extension)
  /, Ctrl+f     find in a PDF · Ctrl+a / Ctrl+c select the page / copy
  Ctrl+p        print
  Ctrl+Shift+c  copy the look (grade and finish) · Ctrl+Shift+v paste it
  Tab, a b e …  edit mode — Tab toggles it, and any tool key enters it:
                v pan · a arrow · c crop · x pixelate · g grade
                n signature (N adopts a new one)
                b e h p t box/ellipse/highlight/pen/text — one toolbar
                slot, wearing the last one used (hold it for the list)
                1-9 color · +/- stroke size · 0 reset all edits
                u / U undo / redo · r / R rotate · H / V flip
                video: i/o trim in/out · ; / ' start / end a cut
  s …           save: s s a new version (-vN) · s p/j/a/w/g/m/d/v export
                PNG/JPEG/AVIF/WebP or WebM/GIF/MP4/PDF/SVG · s f this frame
                · s y clipboard · s . repeat · s o save and show it
                (a capital second letter opens that save's settings)
                S save as… (format, quality, name, audio, keyframe copy)
                · Alt+s save this frame · Alt+S save frame as…
                Ctrl+s overwrite in place
";

fn main() {
    let _ = START.set(Instant::now());

    // Argv by hand (§4.1): a clap parse is measurable next to a 250 ms budget,
    // and there are only paths plus a few boolean flags.
    let (source, launch) = match parse_args(std::env::args_os().skip(1)) {
        Ok(Args::Run(source, launch)) => (source, launch),
        Ok(Args::Batch(request)) => std::process::exit(batch(&request)),
        Ok(Args::Done) => return,
        Err(code) => std::process::exit(code),
    };
    init_log("info");
    let (path, named, screenshot) = match source {
        // A kept screenshot opened again is the screenshot session it was.
        Source::Open(p) => {
            let dest = dlv_doc::kept::root()
                .filter(|root| dlv_doc::kept::is_kept(root, &p))
                .and(p.file_name())
                .map(|name| screenshots_dir().join(name));
            let screenshot = dest.map(|dest| (p.clone(), dest));
            (Some(p), None, screenshot)
        }
        // The first named file is what opens; the rest are where the arrows go.
        Source::List(files) => (files.first().cloned(), Some(files), None),
        // A bare `delightviewer` opens a window with nothing in it rather than
        // printing usage and leaving. Usage is what `--help` is for; a viewer
        // that can open a file from inside itself has somewhere to put you.
        Source::Blank => (None, None, None),
        Source::Stdin => match stdin_screenshot() {
            Ok(s) => (Some(s.kept.clone()), None, Some((s.kept, s.dest))),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        },
    };

    // Yesterday's screenshots go, and this one is off limits to that sweep, in
    // this window and any other, until this window closes.
    let _held = screenshot
        .as_ref()
        .and_then(|(kept, _)| dlv_doc::kept::hold(kept));
    std::thread::spawn(|| {
        if let Some(root) = dlv_doc::kept::root() {
            dlv_doc::kept::sweep(&root, std::time::SystemTime::now());
        }
    });

    // Workers first, window second — the decode is already running while wgpu
    // negotiates an adapter (§4.1).
    let library = state::Library::start(path.as_deref(), named);

    let event_loop = match EventLoop::<Wake>::with_user_event().build() {
        Ok(e) => e,
        Err(e) => {
            eprintln!("error: could not start the event loop: {e}");
            std::process::exit(1);
        }
    };
    let proxy = event_loop.create_proxy();
    library.set_waker(std::sync::Arc::new(move || {
        let _ = proxy.send_event(Wake);
    }));
    let options = app::LaunchOptions {
        edit: launch.edit,
        info: launch.info,
        autoplay: launch.autoplay,
        screenshot,
    };
    let mut app = app::App::new(path, library, options);
    let result = event_loop.run_app(&mut app);
    remove_scratch_dir();
    if let Err(e) = result {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}

/// The launch-mode flags, applied once the first document lands.
#[derive(Debug, Default, PartialEq, Eq)]
struct Launch {
    edit: bool,
    info: bool,
    autoplay: bool,
}

/// Where the picture comes from.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    /// One file, or a folder's first file.
    Open(PathBuf),
    /// Several paths, each folder expanded in its place: the files the arrows
    /// walk, in this order, with no path twice. Never empty.
    List(Vec<PathBuf>),
    /// `-`: image bytes on stdin — the screenshot pipe.
    Stdin,
    /// No file named: a window with nothing in it.
    Blank,
}

/// What the command line asked for.
#[derive(Debug, PartialEq, Eq)]
enum Args {
    Run(Source, Launch),
    /// `--export`, `--paste-look`, `--clear-edits` or `--has-edits`: many
    /// files, no window (`dlv_doc::batch`).
    Batch(dlv_doc::batch::Request),
    /// Already printed something and there is nothing left to do.
    Done,
}

/// `Err(exit_code)` on a usage error; everything else is an [`Args`].
/// `args` is the command line without the program's name.
fn parse_args<I>(args: I) -> Result<Args, i32>
where
    I: IntoIterator<Item = std::ffi::OsString>,
{
    let mut args = args.into_iter().peekable();
    // A batch mode is the first argument or not one at all, and is told
    // apart before anything the window needs is looked at.
    if args
        .peek()
        .and_then(|a| a.to_str())
        .is_some_and(dlv_doc::batch::is_mode)
    {
        return match dlv_doc::batch::parse(args) {
            Ok(dlv_doc::batch::Parsed::Run(request)) => Ok(Args::Batch(request)),
            Ok(dlv_doc::batch::Parsed::Help) => {
                print!("{HELP}");
                Ok(Args::Done)
            }
            Err(e) => {
                eprintln!("error: {e}\n\n{HELP}");
                Err(2)
            }
        };
    }
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut launch = Launch::default();
    for arg in args {
        match arg.to_str() {
            Some("-h") | Some("--help") => {
                print!("{HELP}");
                return Ok(Args::Done);
            }
            Some("-V") | Some("--version") => {
                println!("delightviewer {}", env!("CARGO_PKG_VERSION"));
                return Ok(Args::Done);
            }
            Some("--edit") => launch.edit = true,
            Some("--info") => launch.info = true,
            Some("--autoplay") => launch.autoplay = true,
            Some(s) if dlv_doc::batch::is_mode(s) => {
                eprintln!("error: {s} must be the first argument\n\n{HELP}");
                return Err(2);
            }
            Some(s) if s.starts_with('-') && s.len() > 1 => {
                eprintln!("error: unknown option {s}\n\n{HELP}");
                return Err(2);
            }
            _ => paths.push(PathBuf::from(arg)),
        }
    }
    Ok(Args::Run(source(paths)?, launch))
}

/// What the paths on the command line open. Prints its own error and returns
/// the exit code on a mistake.
fn source(paths: Vec<PathBuf>) -> Result<Source, i32> {
    let stdin = |p: &PathBuf| p.as_os_str() == "-";
    match paths.as_slice() {
        [] => return Ok(Source::Blank),
        [one] if stdin(one) => return Ok(Source::Stdin),
        // A stream URL is opened as it was typed: it has no canonical form and
        // nothing on disk to exist. `dv_media::is_stream_url` is the same
        // predicate every downstream file assumption steps aside on.
        [one] if dv_media::is_stream_url(one) => return Ok(Source::Open(one.clone())),
        _ => {}
    }
    // Stdin and a stream are each a session of their own, with nothing to
    // walk to. The URL is not printed: it can carry a password.
    if paths.iter().any(stdin) {
        eprintln!("error: - (stdin) opens on its own, not with other files\n\n{HELP}");
        return Err(2);
    }
    if paths.iter().any(|p| dv_media::is_stream_url(p)) {
        eprintln!("error: a stream opens on its own, not with other files\n\n{HELP}");
        return Err(2);
    }
    // A **named** file that is not there is still an error: the caller said
    // which file they wanted and it is not the blank state they get.
    if let Some(missing) = paths.iter().find(|p| !p.exists()) {
        eprintln!("error: {} does not exist", missing.display());
        return Err(1);
    }
    let no_files = |folder: &Path| -> Result<Source, i32> {
        eprintln!("error: no files to open in {}", folder.display());
        Err(1)
    };
    // Canonicalized once, here, so that every later comparison — decode
    // results against the displayed file, the sibling list against its
    // members — is comparing the same spelling of the same path.
    let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    if let [one] = paths.as_slice() {
        let path = canonical(one);
        if !path.is_dir() {
            return Ok(Source::Open(path));
        }
        // A folder opens on its first file, exactly as if that file had been
        // named: the folder's own listing is what the arrows walk.
        return match dlv_doc::siblings::list(&path).into_iter().next() {
            Some(first) => Ok(Source::Open(first)),
            None => no_files(one),
        };
    }
    // Several paths are the listing itself. A named file stays whatever its
    // extension; a folder adds its openable files, not its subfolders.
    let mut files: Vec<PathBuf> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for path in &paths {
        let path = canonical(path);
        let members = match path.is_dir() {
            true => dlv_doc::siblings::list(&path),
            false => vec![path],
        };
        for member in members {
            if seen.insert(member.clone()) {
                files.push(member);
            }
        }
    }
    if files.is_empty() {
        // Every path was a folder, and every folder had nothing to open.
        return paths.first().map_or(Err(1), |folder| no_files(folder));
    }
    Ok(Source::List(files))
}

/// A batch run, start to finish: the exit status it ends with.
///
/// Nothing graphical is touched — no event loop, no adapter, no window — and
/// the log stays at warnings, because stderr is where the summary goes and a
/// caller reading it should find the summary there.
fn batch(request: &dlv_doc::batch::Request) -> i32 {
    init_log("warn");
    let Some(store) = dlv_doc::store::Store::user() else {
        eprintln!("error: no data directory (neither XDG_DATA_HOME nor HOME is set)");
        return 1;
    };
    let mode = &request.mode;
    let out = std::sync::Mutex::new(std::io::stdout());
    let emit = |line: &dlv_doc::batch::Line| {
        if let Some(text) = line.render(mode) {
            use std::io::Write;
            // One lock per line, and a flush with it: a caller reads these as
            // they come to drive a progress bar, and a pipe would otherwise
            // hold them until the end.
            let mut out = out.lock().unwrap_or_else(|e| e.into_inner());
            let _ = writeln!(out, "{text}");
            let _ = out.flush();
        }
    };
    match dlv_doc::batch::run(request, &store, &emit) {
        Ok(summary) => {
            // `--has-edits` is a question: a file it cannot read has no
            // edit as far as the answer goes, and the answer is the output.
            if *mode == dlv_doc::batch::Mode::HasEdits {
                return 0;
            }
            eprintln!("{}", summary.sentence(mode));
            summary.exit_code()
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// A stdin picture, parked on disk where the decode pipeline can reach it.
struct StdinScreenshot {
    /// The file actually opened (`dlv_doc::kept`).
    kept: PathBuf,
    /// Where a default save puts it instead: the screenshots folder, same name.
    dest: PathBuf,
}

/// The most of stdin read as a picture. A screenshot is megabytes; an endless
/// pipe must not fill memory.
const MAX_STDIN: u64 = 1 << 30;

/// Read the whole of stdin into a file of its own.
///
/// A file rather than an in-memory decode because everything downstream —
/// the worker pipeline, the sibling scan, the file watcher — speaks paths,
/// and one write is not measurable next to a decode.
fn stdin_screenshot() -> Result<StdinScreenshot, String> {
    use std::io::Read;
    let mut bytes = Vec::new();
    // One byte past the cap is read, so a longer stream is told apart from
    // one exactly at it.
    std::io::stdin()
        .lock()
        .take(MAX_STDIN + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("reading stdin: {e}"))?;
    if bytes.len() as u64 > MAX_STDIN {
        return Err(format!(
            "stdin is larger than {} MiB, more than delightviewer reads",
            MAX_STDIN >> 20
        ));
    }
    if bytes.is_empty() {
        return Err("stdin was empty".to_string());
    }
    let root = dlv_doc::kept::root().ok_or("no cache directory (HOME is not set)")?;
    let stem = format!("screenshot-{}", timestamp());
    let kept = dlv_doc::kept::keep(&root, &stem, sniff_ext(&bytes), &bytes)
        .map_err(|e| format!("{}: {e}", root.display()))?;
    let dest = screenshots_dir().join(kept.file_name().unwrap_or_default());
    Ok(StdinScreenshot { kept, dest })
}

/// Where a screenshot's default save lands: the desktop's own screenshot
/// folder when the session says where that is, `~/Pictures/Screenshots`
/// otherwise. Created on first save, not here — a session that only copies
/// to the clipboard leaves no trace.
fn screenshots_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("SYSTEM_SCREENSHOT_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join("Pictures").join("Screenshots")
}

/// Local wall-clock, `YYYY-MM-DD_HH-MM-SS` — the name satty's pipeline used,
/// kept. Local time is date(1)'s whole job, and hand-rolling a timezone
/// database is not this program's; the epoch-seconds fallback only exists so
/// a machine with no `date` still gets a unique, sortable name.
fn timestamp() -> String {
    if let Ok(out) = std::process::Command::new("date")
        .arg("+%Y-%m-%d_%H-%M-%S")
        .output()
    {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() {
                return s;
            }
        }
    }
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    format!("{secs}")
}

/// The extension the bytes say they are. Only the formats a screenshot or a
/// clipboard pipe plausibly carries; anything unrecognized is called `png`
/// and the decoder itself has the last word.
fn sniff_ext(bytes: &[u8]) -> &'static str {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => "png",
        [0xFF, 0xD8, 0xFF, ..] => "jpg",
        [b'G', b'I', b'F', b'8', ..] => "gif",
        [b'B', b'M', ..] => "bmp",
        b if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" => "webp",
        b if b.len() >= 12 && &b[4..8] == b"ftyp" => "avif",
        _ => "png",
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use dlv_doc::batch::{Mode, Request};

    /// Whatever crate logs a stream's URL, the line written carries no
    /// password, and is otherwise env_logger's own line.
    #[test]
    fn the_log_never_writes_a_urls_userinfo() {
        #[derive(Clone, Default)]
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let sink = Sink::default();
        let logger = env_logger::Builder::new()
            .filter_level(log::LevelFilter::Info)
            .write_style(env_logger::WriteStyle::Never)
            .target(env_logger::Target::Pipe(Box::new(sink.clone())))
            .build();
        let url = "rtsp://admin:hunter2@cam.local/live";
        log::Log::log(
            &Redacting(logger),
            &log::Record::builder()
                .args(format_args!("open {url}: refused"))
                .level(log::Level::Warn)
                .target("dv_playback::controller")
                .build(),
        );
        let out = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
        assert!(out.starts_with('[') && out.contains(" WARN "), "{out}");
        assert!(
            out.ends_with("dv_playback::controller] open rtsp://cam.local/live: refused\n"),
            "{out}"
        );
    }

    /// A name somebody else took first, a directory or a symlink, is passed
    /// over and left as it was; the folder made is private.
    #[test]
    fn a_private_dir_is_new_and_never_one_that_was_there() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        std::fs::create_dir(base.path().join("taken")).unwrap();
        std::os::unix::fs::symlink(base.path().join("taken"), base.path().join("link")).unwrap();
        let names = ["taken", "link", "fresh"].map(String::from);
        let dir = create_private_dir(base.path(), names.into_iter()).unwrap();
        assert_eq!(dir, base.path().join("fresh"));
        let mode = std::fs::symlink_metadata(&dir)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o700, "{mode:o}");
        // Nothing left to try is an error, not a folder that was there.
        assert!(create_private_dir(base.path(), ["taken".to_string()].into_iter()).is_err());
        // One folder per process, the same one every time.
        assert_eq!(scratch_dir().unwrap(), scratch_dir().unwrap());
    }

    fn parse(args: &[&str]) -> Result<Args, i32> {
        parse_args(args.iter().map(std::ffi::OsString::from))
    }

    /// The window's own command lines read exactly as they did before the
    /// batch modes: one file or none, `-`, a stream, the three flags, and
    /// the same exit codes for the same mistakes.
    #[test]
    fn the_single_file_forms_parse_as_before() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.png");
        std::fs::write(&file, b"x").unwrap();
        let canonical = file.canonicalize().unwrap();
        let name = file.to_str().unwrap();

        assert_eq!(parse(&[]), Ok(Args::Run(Source::Blank, Launch::default())));
        assert_eq!(
            parse(&["-"]),
            Ok(Args::Run(Source::Stdin, Launch::default()))
        );
        assert_eq!(
            parse(&[name]),
            Ok(Args::Run(
                Source::Open(canonical.clone()),
                Launch::default()
            ))
        );
        let all = Launch {
            edit: true,
            info: true,
            autoplay: true,
        };
        assert_eq!(
            parse(&["--edit", name, "--info", "--autoplay"]),
            Ok(Args::Run(Source::Open(canonical.clone()), all))
        );
        assert_eq!(
            parse(&["--info", "-"]),
            Ok(Args::Run(
                Source::Stdin,
                Launch {
                    info: true,
                    ..Launch::default()
                }
            ))
        );
        assert_eq!(
            parse(&["rtsp://camera.local/stream"]),
            Ok(Args::Run(
                Source::Open(PathBuf::from("rtsp://camera.local/stream")),
                Launch::default()
            ))
        );
        assert_eq!(parse(&["--help"]), Ok(Args::Done));
        assert_eq!(parse(&["-V"]), Ok(Args::Done));

        let missing = dir.path().join("gone.png");
        assert_eq!(parse(&[missing.to_str().unwrap()]), Err(1));
        assert_eq!(parse(&["-", name]), Err(2));
        assert_eq!(parse(&["--frobnicate", name]), Err(2));
        // A batch mode anywhere but first is a mistake, not a file.
        assert_eq!(parse(&[name, "--export"]), Err(2));
        assert_eq!(parse(&["--edit", "--has-edits", name]), Err(2));
    }

    /// A folder of `names`, each file holding one byte.
    fn folder(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in names {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        dir
    }

    fn run(source: Source) -> Result<Args, i32> {
        Ok(Args::Run(source, Launch::default()))
    }

    /// Several files are the listing, in the order given, and a file named
    /// with an extension the folder scan would skip is kept.
    #[test]
    fn several_files_are_walked_in_the_order_given() {
        let tmp = folder(&["a.jpg", "b.png", "c.pdf", "notes.txt"]);
        let dir = tmp.path().canonicalize().unwrap();
        let arg = |name: &str| dir.join(name).to_str().unwrap().to_string();
        let (c, a, notes) = (arg("c.pdf"), arg("a.jpg"), arg("notes.txt"));
        assert_eq!(
            parse(&[&c, &a, &notes]),
            run(Source::List(vec![
                dir.join("c.pdf"),
                dir.join("a.jpg"),
                dir.join("notes.txt"),
            ]))
        );
        // A path given twice is there once, where it came first, however it
        // was spelled.
        let again = tmp.path().join("sub/../c.pdf");
        std::fs::create_dir(tmp.path().join("sub")).unwrap();
        assert_eq!(
            parse(&[&c, &a, again.to_str().unwrap(), &a]),
            run(Source::List(vec![dir.join("c.pdf"), dir.join("a.jpg")]))
        );
        // The same file twice is still a listing, of one.
        assert_eq!(parse(&[&a, &a]), run(Source::List(vec![dir.join("a.jpg")])));
    }

    /// One folder opens its first openable file, in the folder's sort, as
    /// if that file had been named. Subfolders and dotfiles are not files to
    /// open, and a folder with nothing to open is the missing file's error.
    #[test]
    fn a_folder_opens_its_first_file() {
        let tmp = folder(&["b.png", "A.jpg", ".hidden.png", "notes.txt"]);
        std::fs::create_dir(tmp.path().join("0-sub")).unwrap();
        std::fs::write(tmp.path().join("0-sub/0.png"), b"x").unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        assert_eq!(
            parse(&[tmp.path().to_str().unwrap()]),
            run(Source::Open(dir.join("A.jpg")))
        );

        let empty = folder(&["notes.txt"]);
        assert_eq!(parse(&[empty.path().to_str().unwrap()]), Err(1));
    }

    /// In a list, each folder becomes its files in its place, and a file the
    /// folder also holds stays where it first came.
    #[test]
    fn a_folder_in_a_list_expands_in_place() {
        let tmp = folder(&["z.png", "b.png", "a.png"]);
        let dir = tmp.path().canonicalize().unwrap();
        let other = folder(&["solo.jpg"]);
        let solo = other.path().canonicalize().unwrap().join("solo.jpg");
        let b = dir.join("b.png");
        assert_eq!(
            parse(&[
                b.to_str().unwrap(),
                tmp.path().to_str().unwrap(),
                solo.to_str().unwrap()
            ]),
            run(Source::List(vec![
                b.clone(),
                dir.join("a.png"),
                dir.join("z.png"),
                solo.clone(),
            ]))
        );
        // A folder with nothing to open adds nothing; a list of only such
        // folders has nothing to open at all.
        let empty = folder(&["notes.txt"]);
        assert_eq!(
            parse(&[empty.path().to_str().unwrap(), solo.to_str().unwrap()]),
            run(Source::List(vec![solo.clone()]))
        );
        let empty2 = folder(&[]);
        assert_eq!(
            parse(&[
                empty.path().to_str().unwrap(),
                empty2.path().to_str().unwrap()
            ]),
            Err(1)
        );
    }

    /// One path that is not there among several is the single missing
    /// file's error; stdin and a stream will not share the command line.
    #[test]
    fn a_list_with_a_missing_path_or_a_session_of_its_own_is_refused() {
        let tmp = folder(&["a.png"]);
        let a = tmp.path().join("a.png");
        let a = a.to_str().unwrap();
        let gone = tmp.path().join("gone.png");
        let gone = gone.to_str().unwrap();
        assert_eq!(parse(&[a, gone]), Err(1));
        assert_eq!(parse(&[gone, a, "elsewhere.png"]), Err(1));
        assert_eq!(parse(&[a, "-"]), Err(2));
        assert_eq!(parse(&["-", "-"]), Err(2));
        assert_eq!(parse(&["rtsp://camera.local/stream", a]), Err(2));
        assert_eq!(parse(&[a, "rtsp://camera.local/stream"]), Err(2));
    }

    /// The flags can come before, between or after the paths, and mean the
    /// same thing wherever they are.
    #[test]
    fn flags_go_anywhere_among_the_paths() {
        let tmp = folder(&["a.png", "b.png", "c.png"]);
        let dir = tmp.path().canonicalize().unwrap();
        let [a, b, c] = ["a.png", "b.png", "c.png"].map(|n| dir.join(n));
        let (sa, sb, sc) = (
            a.to_str().unwrap(),
            b.to_str().unwrap(),
            c.to_str().unwrap(),
        );
        let all = || Launch {
            edit: true,
            info: true,
            autoplay: true,
        };
        let listing = || Source::List(vec![c.clone(), a.clone(), b.clone()]);
        for args in [
            vec!["--edit", "--info", "--autoplay", sc, sa, sb],
            vec![sc, "--edit", sa, "--info", sb, "--autoplay"],
            vec![sc, sa, sb, "--autoplay", "--info", "--edit"],
        ] {
            assert_eq!(parse(&args), Ok(Args::Run(listing(), all())), "{args:?}");
        }
        assert_eq!(
            parse(&[sc, "--info", sa]),
            Ok(Args::Run(
                Source::List(vec![c.clone(), a.clone()]),
                Launch {
                    info: true,
                    ..Launch::default()
                }
            ))
        );
    }

    #[test]
    fn a_batch_mode_first_is_a_batch() {
        assert_eq!(
            parse(&[
                "--export",
                "--out",
                "x",
                "a.jpg",
                "--quality",
                "80",
                "b.CR2"
            ]),
            Ok(Args::Batch(Request {
                mode: Mode::Export {
                    out: Some(PathBuf::from("x")),
                    quality: 80,
                },
                files: vec![PathBuf::from("a.jpg"), PathBuf::from("b.CR2")],
            }))
        );
        // Files a batch names need not exist yet to parse: each one that does
        // not is that file's failure, not the command line's.
        assert_eq!(
            parse(&["--clear-edits", "nowhere.jpg"]),
            Ok(Args::Batch(Request {
                mode: Mode::ClearEdits,
                files: vec![PathBuf::from("nowhere.jpg")],
            }))
        );
        assert_eq!(parse(&["--paste-look", "--help"]), Ok(Args::Done));
        assert_eq!(parse(&["--export"]), Err(2));
        assert_eq!(parse(&["--has-edits", "a", "--edit"]), Err(2));
        assert_eq!(parse(&["--export", "a", "--quality", "0"]), Err(2));
    }
}
