//! File operations (§5, §6 M1): `y` copy, `Y` copy path, `d` trash with undo,
//! `r` rename.
//!
//! Everything here shells out. `wl-copy` and `gio` are spawned CLIs, not
//! crates (§Constraints): a Wayland clipboard needs a process that outlives
//! the copy to serve the data, which is exactly what `wl-copy` is for and
//! exactly what a library inside a process that is about to quit cannot do.
//! `gio trash` is the freedesktop trash implementation already installed, and
//! it puts files where the desktop's own "restore" expects them.
//!
//! Nothing here blocks the event loop **at all**. Every function below is
//! blocking by design — spawning a process and waiting for it is the shape of
//! all of this — and the `_async` wrappers are what the app actually calls: a
//! transient thread per operation, answering on the library's own [`Msg`]
//! channel and ringing the same doorbell every worker rings. The only things
//! left on the event loop are the two that are a single syscall (`rename`,
//! `delete`) and the fence that refuses a path that is not a file.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{Arc, OnceLock};

use crate::state::{wake, Msg, Waker};

/// A file operation's outcome, as the toast will phrase it.
#[derive(Debug, Clone)]
pub enum OpResult {
    Ok(String),
    Failed(String),
}

impl OpResult {
    pub fn message(&self) -> &str {
        match self {
            OpResult::Ok(m) | OpResult::Failed(m) => m,
        }
    }

    pub fn is_error(&self) -> bool {
        matches!(self, OpResult::Failed(_))
    }
}

/// Put `text` on the Wayland clipboard.
pub fn copy_text(text: &str) -> OpResult {
    match spawn_wl_copy(&["--type", "text/plain;charset=utf-8"], text.as_bytes()) {
        Ok(()) => OpResult::Ok(format!("Copied {text}")),
        Err(e) => OpResult::Failed(format!("Copy failed: {e}")),
    }
}

/// Put a still image on the clipboard as PNG (§5 `y`).
///
/// PNG rather than the source bytes: it is the one image type every Wayland
/// consumer accepts, and re-encoding an already-decoded RGBA buffer is a few
/// tens of milliseconds even for a large photo. Orientation is baked in here —
/// the clipboard has nowhere to carry an EXIF display transform, so this is
/// the one place the viewer does rotate pixels.
pub fn copy_image_png(png: &[u8]) -> OpResult {
    match spawn_wl_copy(&["--type", "image/png"], png) {
        Ok(()) => OpResult::Ok("Copied image".to_string()),
        Err(e) => OpResult::Failed(format!("Copy failed: {e}")),
    }
}

/// A clipboard copy as one whole job, on a thread of its own.
///
/// `encode` is the expensive half and it differs per key: `y` orients and
/// encodes the decoded still, `s y` bakes the edit first, Enter in a screenshot
/// session bakes and then quits. All three are tens of milliseconds of PNG
/// encode (a `bake` is more) followed by a pipe write and a wait on `wl-copy`'s
/// fork, and none of it has any business inside a frame.
///
/// The toast **waits for the answer** rather than going up optimistically: a
/// copy leaves nothing on screen for a premature message to keep up with, so
/// there is nothing to gain and a wrong "Copied image" to lose.
pub fn copy_async<F>(quit: bool, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>, encode: F)
where
    F: FnOnce() -> Result<Vec<u8>, String> + Send + 'static,
{
    std::thread::spawn(move || {
        let result = match encode() {
            Ok(png) => copy_image_png(&png),
            Err(e) => OpResult::Failed(format!("Copy failed: {e}")),
        };
        if tx.send(Msg::Clipboard { result, quit }).is_ok() {
            wake(&waker);
        }
    });
}

fn spawn_wl_copy(args: &[&str], data: &[u8]) -> Result<(), String> {
    let mut child = Command::new("wl-copy")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("wl-copy: {e}"))?;
    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| "wl-copy: no stdin".to_string())?;
        stdin.write_all(data).map_err(|e| format!("wl-copy: {e}"))?;
    }
    // wl-copy forks a server and the foreground process exits immediately, so
    // this wait is short and must happen — leaving a zombie behind for the
    // lifetime of the viewer would be worse.
    let status = child.wait().map_err(|e| format!("wl-copy: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("wl-copy exited with {status}"))
    }
}

/// Encode RGBA to PNG with the display orientation applied.
pub fn encode_png(
    width: u32,
    height: u32,
    rgba: &[u8],
    orientation: dlv_doc::Orientation,
) -> Result<Vec<u8>, String> {
    let (w, h, pixels) = orient_pixels(width, height, rgba, orientation);
    let buf = image::RgbaImage::from_raw(w, h, pixels)
        .ok_or_else(|| "image buffer size mismatch".to_string())?;
    let mut out = std::io::Cursor::new(Vec::new());
    buf.write_to(&mut out, image::ImageFormat::Png)
        .map_err(|e| e.to_string())?;
    Ok(out.into_inner())
}

/// Apply an EXIF orientation to a pixel buffer. The viewer draws orientation
/// as a UV transform everywhere else (§4.2); this exists only because the
/// clipboard is a pixel destination with no transform to carry.
fn orient_pixels(
    w: u32,
    h: u32,
    rgba: &[u8],
    orientation: dlv_doc::Orientation,
) -> (u32, u32, Vec<u8>) {
    use dlv_doc::Orientation as O;
    if orientation == O::Normal || rgba.len() < (w as usize * h as usize * 4) {
        return (w, h, rgba.to_vec());
    }
    let (dw, dh) = orientation.apply_to_size(w, h);
    let mut out = vec![0u8; dw as usize * dh as usize * 4];
    for y in 0..h as usize {
        for x in 0..w as usize {
            // Where source (x, y) lands in the display image.
            let (dx, dy) = match orientation {
                O::Normal => (x, y),
                O::FlipH => (w as usize - 1 - x, y),
                O::Rotate180 => (w as usize - 1 - x, h as usize - 1 - y),
                O::FlipV => (x, h as usize - 1 - y),
                O::Transpose => (y, x),
                O::Rotate90 => (h as usize - 1 - y, x),
                O::Transverse => (h as usize - 1 - y, w as usize - 1 - x),
                O::Rotate270 => (y, w as usize - 1 - x),
            };
            let src = (y * w as usize + x) * 4;
            let dst = (dy * dw as usize + dx) * 4;
            out[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
        }
    }
    (dw, dh, out)
}

/// What an open-a-file request came back with. `Canceled` is a first-class
/// answer, not a failure: closing the picker is a decision.
pub enum Picked {
    File(PathBuf),
    Canceled,
    Failed(String),
}

/// `o` — the desktop's own file chooser, off the event loop.
///
/// The dialog blocks for as long as someone is looking at it, which on a
/// terminal file chooser is "until yazi exits". So it runs on a thread and
/// answers on a channel, and the caller rings the event loop's doorbell when
/// it does — the same shape every other worker in the app has.
pub fn pick_file(waker: crate::state::Waker) -> std::sync::mpsc::Receiver<Picked> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let filter = dlv_doc::siblings::OPENABLE_EXTENSIONS;
        let answer = match crate::dbus::pick_file("Open a media file", filter) {
            Ok(Some(path)) => Picked::File(path),
            Ok(None) => Picked::Canceled,
            Err(e) => {
                log::warn!("file chooser: {e}");
                Picked::Failed(e)
            }
        };
        let _ = tx.send(answer);
        waker();
    });
    rx
}

/// `s o` — show a saved file where it lives, selected.
///
/// Two answers, in order of how much they say. `ShowItems` puts the file
/// manager on the folder with *this file* picked out, which is what somebody
/// who has just saved a `-v3` actually wants to see; a desktop with no such
/// service gets the folder opened by whatever `xdg-open` is configured with,
/// which is the same place without the pointing finger.
///
/// Blocking, like everything else here — the caller runs it on a thread.
pub fn reveal(path: &Path) -> Result<(), String> {
    require_path(path)?;
    let first = match crate::dbus::show_in_file_manager(path) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    log::debug!("ShowItems unavailable ({first}); opening the folder instead");
    let dir = path.parent().unwrap_or(Path::new("."));
    let status = Command::new("xdg-open")
        .arg(dir)
        .status()
        .map_err(|e| format!("xdg-open: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{first}; xdg-open exited with {status}"))
    }
}

/// The only schemes a *document* is allowed to steer the desktop at.
///
/// A link in a PDF is a string somebody else wrote, and `xdg-open` will open
/// very nearly anything: a `file://` walks the reader's disk, and a scheme a
/// desktop has registered a handler for can be a program with an argument in
/// it. So this is an allowlist rather than a denylist — three schemes that go
/// to a browser or a mail client and nowhere else — and it is short because
/// the list of things that could be added to it safely is short.
const LINK_SCHEMES: [&str; 3] = ["http://", "https://", "mailto:"];

/// Will the viewer hand this URI to the desktop?
///
/// Whitespace and control characters disqualify it outright, before the scheme
/// is even looked at: a URI that needs trimming to be recognized is a URI with
/// a second one hidden behind the newline, and `xdg-open` is not the place to
/// find out which half wins. Nothing is normalized here for the same reason —
/// what is checked has to be exactly what is spawned.
pub fn openable_uri(uri: &str) -> bool {
    if uri.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return false;
    }
    // Case-insensitive on the scheme alone, which is the part the RFC says is
    // case-insensitive; the rest of the string is never touched.
    let lower = uri.to_ascii_lowercase();
    LINK_SCHEMES.iter().any(|scheme| {
        lower
            .strip_prefix(scheme)
            .is_some_and(|rest| !rest.is_empty())
    })
}

/// Follow a document's link with whatever the desktop opens it with (`§6 M8`'s
/// neighbor — a link is read, not edited).
///
/// The allowlist is checked **here** as well as at the call site, so there is
/// no path to `xdg-open` that skipped it. Blocking, like everything else in
/// this module — the caller runs it on a thread.
pub fn open_uri(uri: &str) -> Result<(), String> {
    // A `mailto:` loses every query key but the four a mail client needs, and
    // what is left is what gets checked and spawned.
    let uri = dlv_doc::link::trim_mailto(uri);
    let uri = uri.as_ref();
    if !openable_uri(uri) {
        return Err(format!("{uri}: not a scheme this viewer opens"));
    }
    // No `--` guard, and none is needed: xdg-open has no end-of-options
    // marker (its argument loop rejects *anything* starting with a dash), and
    // the allowlist above has already established that this one starts with a
    // scheme. The two facts have to be read together, which is why they are
    // written down together.
    let status = Command::new("xdg-open")
        .arg(uri)
        .status()
        .map_err(|e| format!("xdg-open: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("xdg-open exited with {status}"))
    }
}

/// A trash that can be put back (§5 `d` + undo toast).
#[derive(Debug, Clone)]
pub struct Trashed {
    pub original: PathBuf,
    /// The `trash:///…` URI the entry landed under. `gio trash --restore`
    /// insists on this, not on the original path — and it is resolved at trash
    /// time rather than at undo time, so a later trash of the same name cannot
    /// steer the restore at the wrong file.
    uri: Option<String>,
}

impl Trashed {
    /// A handle for a trash that has been *started*. The undo toast goes up
    /// before `gio` has run (`App::trash` says why), so the URI arrives later —
    /// [`Msg::Trashed`] carries it, and [`Self::set_uri`] fills it in. An undo
    /// pressed in the gap still works: [`untrash`] resolves the URI itself when
    /// it has none.
    pub fn pending(original: PathBuf) -> Trashed {
        Trashed {
            original,
            uri: None,
        }
    }

    pub fn set_uri(&mut self, uri: Option<String>) {
        self.uri = uri;
    }
}

/// A destructive operation must never be handed a path that is not one.
///
/// This is not defensive padding; it is a real bug's fence. `App::path()`
/// answers the **empty path** when no file is open, and `gio trash ""`
/// resolves that against the process's working directory — so a `d` on the
/// blank state trashed the whole directory delightviewer had been launched
/// from. The router refuses those commands now, and this refuses them again
/// here, because the router is a list somebody has to remember to add to and
/// this is the last gate before a subprocess that deletes things.
pub fn require_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("no file is open".to_string());
    }
    if path.is_dir() {
        return Err(format!("{} is a directory", path.display()));
    }
    Ok(())
}

/// `gio trash` the file. Returns the handle the undo toast needs.
pub fn trash(path: &Path) -> Result<Trashed, String> {
    require_path(path)?;
    let output = Command::new("gio")
        .arg("trash")
        .arg(path)
        .output()
        .map_err(|e| format!("gio: {e}"))?;
    if !output.status.success() {
        return Err(stderr_or(&output.stderr, "gio trash failed"));
    }
    Ok(Trashed {
        original: path.to_path_buf(),
        uri: trash_uri_for(path),
    })
}

/// `d`, off the event loop: two `gio` spawns, each of which is a process start
/// and a wait on it.
///
/// The undoable toast is **already up** when this begins — the file has visibly
/// left the screen by then, and a notice that lagged its disappearance by two
/// process starts would be the one moment the viewer looked stuck. The app
/// corrects itself from [`Msg::Trashed`]: `Ok` fills the URI into the offer that
/// is up, `Err` puts the file back in the listing and says what went wrong.
///
/// [`require_path`] is *not* left to this thread. The fence has to have passed
/// before the view acts as though the file is gone, so the caller runs it first
/// and this runs it again, as it always did.
pub fn trash_async(path: PathBuf, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>) {
    std::thread::spawn(move || {
        let answer = trash(&path).map(|t| t.uri);
        if tx.send(Msg::Trashed(path, answer)).is_ok() {
            wake(&waker);
        }
    });
}

/// `u`, off the event loop.
///
/// Pessimistic where [`trash_async`] is optimistic, and deliberately so: a file
/// *leaving* is something the eye has already seen happen, so the toast may as
/// well assume it worked, but a file coming **back** is not on screen until the
/// restore has actually run. Nothing moves until this answers
/// ([`Msg::Untrashed`]), which also means there is no rollback to get wrong.
pub fn untrash_async(t: Trashed, tx: Sender<Msg>, waker: Arc<OnceLock<Waker>>) {
    std::thread::spawn(move || {
        let answer = untrash(&t);
        if tx.send(Msg::Untrashed(t.original, answer)).is_ok() {
            wake(&waker);
        }
    });
}

/// Find the `trash:///…` URI whose recorded original path is `path`.
///
/// `gio trash --list` prints `<uri>\t<original path>` per entry. The newest
/// entry for a path is the one just created, and gio lists newest first.
fn trash_uri_for(path: &Path) -> Option<String> {
    let output = Command::new("gio")
        .arg("trash")
        .arg("--list")
        .output()
        .ok()?;
    let listing = String::from_utf8_lossy(&output.stdout);
    let wanted = path.to_string_lossy();
    listing
        .lines()
        .find_map(|line| match line.split_once('\t') {
            Some((uri, original)) if original.trim() == wanted => Some(uri.trim().to_string()),
            _ => None,
        })
}

/// Put a trashed file back where it came from.
pub fn untrash(t: &Trashed) -> Result<(), String> {
    let uri = t
        .uri
        .clone()
        .or_else(|| trash_uri_for(&t.original))
        .ok_or_else(|| "no trash entry for this file".to_string())?;
    let output = Command::new("gio")
        .arg("trash")
        .arg("--restore")
        .arg(&uri)
        .output()
        .map_err(|e| format!("gio: {e}"))?;
    if !output.status.success() {
        return Err(stderr_or(&output.stderr, "restore failed"));
    }
    Ok(())
}

/// Delete outright (§5 `D`) — no trash, no undo.
///
/// The deliberate twin of [`trash`]: `d` is the one you press without thinking
/// because it can be taken back, and `D` is the one you press when you have
/// looked at the file and are sure. Nothing here is recoverable, which is why
/// it is on the shifted key and why the toast that follows says so.
pub fn delete(path: &Path) -> Result<(), String> {
    require_path(path)?;
    std::fs::remove_file(path).map_err(|e| e.to_string())
}

/// Rename in place (§5 `r`). The new name is taken relative to the file's own
/// directory, so typing a bare name is a rename and typing a path is a move —
/// both of which are what someone editing the name would expect.
pub fn rename(path: &Path, new_name: &str) -> Result<PathBuf, String> {
    require_path(path)?;
    let new_name = new_name.trim();
    if new_name.is_empty() {
        return Err("name cannot be empty".to_string());
    }
    if new_name.contains('/') {
        return Err("name cannot contain '/'".to_string());
    }
    let dir = path.parent().unwrap_or(Path::new("."));
    let target = dir.join(new_name);
    if target == path {
        return Ok(target);
    }
    if target.exists() {
        return Err(format!("{new_name} already exists"));
    }
    std::fs::rename(path, &target).map_err(|e| e.to_string())?;
    Ok(target)
}

fn stderr_or(stderr: &[u8], fallback: &str) -> String {
    let msg = String::from_utf8_lossy(stderr).trim().to_string();
    if msg.is_empty() {
        fallback.to_string()
    } else {
        msg
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fence in front of `xdg-open`. Three schemes go through and the
    /// interesting failures are the ones that *look* like they should:
    /// a `file://` walking the reader's disk, a handler-registered scheme with
    /// a program behind it, and a URI with a second one hidden after a
    /// newline.
    #[test]
    fn only_three_schemes_reach_the_desktop() {
        assert!(openable_uri("https://example.com/docs"));
        assert!(openable_uri("http://example.com"));
        assert!(openable_uri("mailto:someone@example.com"));
        // The scheme is the case-insensitive part, and only it.
        assert!(openable_uri("HTTPS://Example.com/A"));

        assert!(!openable_uri("file:///etc/passwd"));
        assert!(!openable_uri("javascript:alert(1)"));
        assert!(!openable_uri("smb://host/share"));
        assert!(!openable_uri("/etc/passwd"));
        assert!(!openable_uri(""));
        // A scheme with nothing after it opens nothing and says nothing.
        assert!(!openable_uri("https://"));
        assert!(!openable_uri("mailto:"));
        // Whitespace disqualifies before the scheme is even read, so a leading
        // space cannot smuggle one past and a newline cannot carry a second.
        assert!(!openable_uri(" https://example.com"));
        assert!(!openable_uri("https://example.com\nfile:///etc/passwd"));
        assert!(!openable_uri("https://example.com/a b"));
        // …and the one function that spawns anything checks it again.
        assert!(open_uri("file:///etc/passwd").is_err());
    }

    #[test]
    fn rename_moves_the_file_and_reports_the_new_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        let from = dir.path().join("before.png");
        std::fs::write(&from, b"x").expect("write");
        let to = rename(&from, "after.png").expect("rename");
        assert_eq!(to, dir.path().join("after.png"));
        assert!(to.exists());
        assert!(!from.exists());
    }

    #[test]
    fn rename_refuses_to_clobber_or_escape_the_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.png");
        let b = dir.path().join("b.png");
        std::fs::write(&a, b"x").expect("write");
        std::fs::write(&b, b"y").expect("write");
        assert!(rename(&a, "b.png").is_err(), "must not clobber");
        assert!(rename(&a, "").is_err(), "must not accept an empty name");
        assert!(rename(&a, "  ").is_err());
        assert!(rename(&a, "../escape.png").is_err(), "must not move out");
        // The original is untouched by every rejection.
        assert!(a.exists());
    }

    #[test]
    fn renaming_to_the_same_name_is_a_no_op() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = dir.path().join("a.png");
        std::fs::write(&a, b"x").expect("write");
        assert_eq!(rename(&a, "a.png").expect("rename"), a);
        assert!(a.exists());
    }

    #[test]
    fn a_quarter_turn_swaps_the_axes_and_moves_the_corner() {
        // 2×1, so the rotation is unambiguous: [A B] becomes a column.
        let rgba: Vec<u8> = vec![1, 1, 1, 255, 2, 2, 2, 255];
        let (w, h, out) = orient_pixels(2, 1, &rgba, dlv_doc::Orientation::Rotate90);
        assert_eq!((w, h), (1, 2));
        // A quarter turn clockwise puts the left pixel on top.
        assert_eq!(&out[0..4], &[1, 1, 1, 255]);
        assert_eq!(&out[4..8], &[2, 2, 2, 255]);
    }

    #[test]
    fn an_upright_image_is_passed_through_untouched() {
        let rgba: Vec<u8> = vec![9, 8, 7, 255, 6, 5, 4, 255];
        let (w, h, out) = orient_pixels(2, 1, &rgba, dlv_doc::Orientation::Normal);
        assert_eq!((w, h), (2, 1));
        assert_eq!(out, rgba);
    }

    /// The blank-state bug, pinned. `App::path()` is the empty path with no
    /// file open, and `gio trash ""` resolves it against the working
    /// directory — which is how a stray `d` trashed a whole source tree.
    /// Nothing destructive may accept a path that is not a file.
    #[test]
    fn the_destructive_operations_refuse_a_path_that_is_not_a_file() {
        let empty = Path::new("");
        assert!(trash(empty).is_err());
        assert!(delete(empty).is_err());
        assert!(rename(empty, "whatever.png").is_err());

        // …and a directory is not a file either, whatever it is called.
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(trash(dir.path()).is_err());
        assert!(delete(dir.path()).is_err());
        assert!(dir.path().exists(), "a refused call still removed it");
    }

    #[test]
    fn png_encoding_round_trips_through_the_image_crate() {
        let rgba: Vec<u8> = vec![10, 20, 30, 255, 40, 50, 60, 255];
        let png = encode_png(2, 1, &rgba, dlv_doc::Orientation::Normal).expect("encode");
        let decoded = image::load_from_memory(&png).expect("decode").to_rgba8();
        assert_eq!(decoded.dimensions(), (2, 1));
        assert_eq!(decoded.into_raw(), rgba);
    }
}
