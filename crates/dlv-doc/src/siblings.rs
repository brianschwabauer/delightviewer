//! Sibling navigation (§6 M1): the other openable files sitting next to the
//! one that was opened, in the order yazi shows them.
//!
//! Ordering matches yazi's default listing so that `←`/`→` in the viewer walks
//! the same sequence the cursor would walk in the file manager it was launched
//! from: **alphabetical, case-insensitive, directories excluded**. Yazi's
//! `sort_by = "alphabetical"` with `sort_sensitive = false` is a plain
//! case-folded name compare, *not* a natural/numeric one — `img10.png` sorts
//! before `img9.png` there, and it does here.
//!
//! delightfile says what its order *is*: it leaves the listing as it is on
//! screen — sorted, filtered, searched — in a file named by [`ROWS_ENV`]
//! ([`given_rows`]), and that list is walked as it stands.
//!
//! Membership is decided by extension, which is deliberate: listing a
//! directory of a few thousand files must not open a few thousand files to
//! sniff their magic. Magic-sniffing still happens, but only when a file is
//! actually opened (§4.2) — so the extension list is an *index*, not a
//! decision. The file the viewer was launched with is always a member even if
//! its extension says nothing, because it demonstrably opened.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

/// Extensions the viewer will attempt to open. Cheap first pass only — the
/// real decision is the magic sniff in [`crate::classify`] (§4.2).
/// M10 added the format free wins to this list (§6 M10): `jxl`, `exr` and
/// `hdr` beside the other stills; the ten camera RAWs; `ai`, which is a PDF,
/// beside `pdf`; and the containers ffmpeg was already able to open but the
/// index had never named.
///
/// It stays one **flat const** because the file chooser hands it straight to
/// the XDG portal as a filter (`fileops::pick_file`) — the RAW half is also
/// [`crate::raw::RAW_EXTENSIONS`], which the classifier needs on its own, and a
/// test below pins the two together rather than letting either drift.
pub const OPENABLE_EXTENSIONS: &[&str] = &[
    // stills. Farbfeld (`ff`) is absent: ffmpeg has no decoder for it.
    // `classify::tests` holds a sample of every extension here to its kind.
    "png", "jpg", "jpeg", "jpe", "jfif", "webp", "gif", "bmp", "tif", "tiff", "avif", "heic",
    "heif", "ico", "qoi", "tga", "pnm", "ppm", "pgm", "pbm", "dds", "jxl", "exr", "hdr",
    // vector / documents
    "svg", "svgz", "pdf", "ai", // video
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "m2ts", "ts", "ogv",
    "3gp", "mts", "m2t", "mxf", "vob", "asf", "rm", "rmvb", "3g2", "f4v", "y4m", "divx",
    // audio
    "mp3", "flac", "wav", "ogg", "oga", "opus", "m4a", "aac", "wma", "aiff", "aif", "ape", "mka",
    "ac3", "dts", "amr", "au", "ra", "caf", "w64", "tak", // camera raw
    "dng", "cr2", "cr3", "nef", "arw", "raf", "orf", "rw2", "pef", "srw",
    // 3D models (§6 M11) — also `crate::model::MODEL_EXTENSIONS`, which the
    // classifier needs on its own; a test below pins the two together.
    "stl", "obj", "ply", "3mf",
    // sliced prints (§6 M14) — also `crate::gcode::GCODE_EXTENSIONS`, pinned
    // together by the same test.
    "gcode", "gco", "g",
    // fonts (§6 M13) — shown as a specimen sheet, view-only. woff/woff2 are
    // a Future idea and are deliberately absent.
    "ttf", "otf", "ttc",
];

/// Is `path`'s extension one the viewer indexes as openable?
pub fn is_openable(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .map(|e| OPENABLE_EXTENSIONS.contains(&e.as_str()))
        .unwrap_or(false)
}

/// What [`compare_names`] actually compares: the folded name, then the raw one
/// as the tiebreak. Materializing it lets a sort fold each name **once** rather
/// than twice per comparison — `to_lowercase` is a Unicode case mapping and an
/// allocation, and a 20k-file folder is ~300k comparisons on the cold-start
/// path. Ordering is identical either way; `(String, String)` compares
/// lexicographically, which is the same two-step the comparator spells out.
fn sort_key(name: &str) -> (String, String) {
    (name.to_lowercase(), name.to_owned())
}

/// Yazi's default order: case-folded name compare, with the raw bytes as a
/// tiebreak so `A.png` and `a.png` get a stable (and reproducible) order
/// instead of whichever `read_dir` happened to yield first.
///
/// Sorting a whole listing goes through [`sort_key`] instead — same order, one
/// fold per name. A test below pins the two together.
pub fn compare_names(a: &str, b: &str) -> Ordering {
    match a.to_lowercase().cmp(&b.to_lowercase()) {
        Ordering::Equal => a.cmp(b),
        other => other,
    }
}

/// List the openable files in `dir`, in display order. Directories, dotfiles
/// and unopenable extensions are excluded (yazi hides dotfiles by default too).
pub fn list(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = entries
        .flatten()
        .filter(|e| {
            // `file_type` avoids a stat per entry on every filesystem that
            // fills in d_type, which is all of the ones this runs on.
            e.file_type().map(|t| !t.is_dir()).unwrap_or(false)
        })
        .map(|e| e.path())
        .filter(|p| !is_hidden(p) && is_openable(p))
        .collect();
    sort(&mut out);
    out
}

fn is_hidden(path: &Path) -> bool {
    path.file_name()
        .map(|n| n.to_string_lossy().starts_with('.'))
        .unwrap_or(false)
}

fn sort(paths: &mut [PathBuf]) {
    // Cached key, not a comparator: the comparator would fold both names on
    // every one of the O(n log n) comparisons, where this folds each name once.
    paths.sort_by_cached_key(|p| sort_key(&p.file_name().unwrap_or_default().to_string_lossy()));
}

/// The environment variable delightfile hands its listing over in: the path of
/// a file holding every row, each ending in a NUL.
pub const ROWS_ENV: &str = "DELIGHTFILE_ROWS";

/// The openable files of the listing `path` was opened from, in its order, or
/// `None` when `file` is not that listing: it cannot be read, or `path` is not
/// in it. Hidden files stay, since they were on screen.
pub fn given_rows(file: &Path, path: &Path) -> Option<Vec<PathBuf>> {
    let bytes = std::fs::read(file).ok()?;
    // Folders are spelled the way the viewer spells them, each worked out
    // once, so that a row is the same path a listing would have had.
    let mut folders: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut rows = Vec::new();
    for row in bytes.split(|b| *b == 0).filter(|row| !row.is_empty()) {
        let row = Path::new(as_path(row)?);
        let (folder, name) = (row.parent()?, row.file_name()?);
        let real = folders.entry(folder.to_path_buf()).or_insert_with(|| {
            folder
                .canonicalize()
                .unwrap_or_else(|_| folder.to_path_buf())
        });
        rows.push(real.join(name));
    }
    let at = rows.iter().position(|row| row == path).or_else(|| {
        // The opened row is a link: the viewer was given what it points at.
        rows.iter()
            .position(|row| row.canonicalize().is_ok_and(|real| real == path))
    })?;
    rows[at] = path.to_path_buf();
    rows.retain(|row| row == path || is_openable(row));
    Some(rows)
}

#[cfg(unix)]
fn as_path(row: &[u8]) -> Option<&std::ffi::OsStr> {
    Some(std::os::unix::ffi::OsStrExt::from_bytes(row))
}

#[cfg(not(unix))]
fn as_path(row: &[u8]) -> Option<&std::ffi::OsStr> {
    std::str::from_utf8(row).ok().map(std::ffi::OsStr::new)
}

/// The opened file plus everything the viewer can move to from it.
///
/// Navigation **wraps** in both directions (progress log 2026-08-05): the
/// gesture model is a carousel, and a flick that stops dead at the end of the
/// directory reads as a dropped frame rather than as an edge.
#[derive(Debug, Clone)]
pub struct Siblings {
    files: Vec<PathBuf>,
    index: usize,
    /// The order came with the list ([`given_rows`]) and is nothing this
    /// module could sort by: what joins it goes beside the current file.
    given: bool,
    /// How many times the list has been changed in hand (a save joining it,
    /// a rename, a trash and its undo), as opposed to adopted from a scan. A
    /// scan asked for before such a change may not know about it.
    changes: u64,
}

impl Siblings {
    /// Build the sibling list around `path`, reading the directory **on this
    /// thread**. `path` is always present, even when its extension is not in
    /// [`OPENABLE_EXTENSIONS`] — it opened, so it is openable, whatever the name
    /// claims.
    ///
    /// The viewer does not call this any more: a `read_dir` plus a Unicode-fold
    /// sort of 20 000 names is not something the window may wait for, so the app
    /// starts on [`Self::single`] and [`Self::adopt`]s the listing when the scan
    /// worker delivers it (`dlv-app`'s `state::spawn_scan_worker`). It stays as
    /// the synchronous statement of what that listing *is*, and is what the
    /// tests below build from.
    pub fn for_file(path: &Path) -> Siblings {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let mut files = list(&dir);
        if !files.iter().any(|p| p == &path) {
            files.push(path.clone());
            sort(&mut files);
        }
        let index = files.iter().position(|p| p == &path).unwrap_or(0);
        Siblings {
            files,
            index,
            given: false,
            changes: 0,
        }
    }

    /// No file at all — a bare `delightviewer`, or the folder emptying out
    /// under a run of `d`. Every accessor already answers `None` for it; this
    /// only names the state so callers do not have to fake one with a path
    /// that does not exist.
    pub fn empty() -> Siblings {
        Siblings {
            files: Vec::new(),
            index: 0,
            given: false,
            changes: 0,
        }
    }

    /// A one-file list: the degenerate case (no readable directory), and — since
    /// the scan moved to a worker — **what every session starts on**. One file
    /// is a viewer that can already draw, zoom, edit and save; the only thing it
    /// cannot do is `←`/`→`, for the few milliseconds until [`Self::adopt`].
    pub fn single(path: &Path) -> Siblings {
        Siblings {
            files: vec![path.to_path_buf()],
            index: 0,
            given: false,
            changes: 0,
        }
    }

    /// Fold in a listing that arrived from the scan worker, **keeping the file
    /// on screen selected**.
    ///
    /// The selection is held by identity, not by number — the same rule
    /// [`Self::add`] follows, and for a stronger reason here: the incoming list
    /// is a whole directory and the current index is a position in a list of
    /// one. A current file the scan did not see (an unopenable extension, or a
    /// file written since) joins the listing exactly as [`Self::for_file`] would
    /// have put it there. An empty list, or a current file that has since gone,
    /// keeps what is held: a listing is not worth losing the picture over.
    pub fn adopt(&mut self, mut files: Vec<PathBuf>) {
        let Some(current) = self.files.get(self.index).cloned() else {
            return;
        };
        if !files.iter().any(|p| p == &current) {
            files.push(current.clone());
            // `list` already sorts; only the push can put a name out of place.
            sort(&mut files);
        }
        self.index = files.iter().position(|p| p == &current).unwrap_or(0);
        self.files = files;
    }

    /// [`Self::adopt`] for a list that is already in its order
    /// ([`given_rows`]), which has the current file in it.
    pub fn adopt_given(&mut self, files: Vec<PathBuf>) {
        let current = self.current().map(Path::to_path_buf);
        let Some(index) = files.iter().position(|p| Some(p) == current.as_ref()) else {
            return;
        };
        self.files = files;
        self.index = index;
        self.given = true;
    }

    /// Put a path that is not a member in the list: where its name sorts, or
    /// at `beside` in a list whose order is not ours. Its index.
    fn place(&mut self, path: PathBuf, beside: usize) -> usize {
        self.changes += 1;
        if self.given {
            let at = beside.min(self.files.len());
            self.files.insert(at, path);
            return at;
        }
        self.files.push(path.clone());
        sort(&mut self.files);
        self.files.iter().position(|p| p == &path).unwrap_or(0)
    }

    /// Did the order come with the list ([`Self::adopt_given`])? Such a list
    /// is kept as it was given and never replaced by a folder listing.
    pub fn is_given(&self) -> bool {
        self.given
    }

    /// How many times the list has been changed in hand rather than adopted
    /// from a scan.
    pub fn changes(&self) -> u64 {
        self.changes
    }

    /// Take `path` out of the list, keeping the current file selected. Not
    /// the current file itself: that is [`Self::remove_current`]'s job.
    /// `true` when it was a member.
    pub fn remove(&mut self, path: &Path) -> bool {
        let Some(at) = self.files.iter().position(|p| p == path) else {
            return false;
        };
        if at == self.index {
            return false;
        }
        self.files.remove(at);
        self.changes += 1;
        if at < self.index {
            self.index -= 1;
        }
        true
    }

    pub fn len(&self) -> usize {
        self.files.len()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn index(&self) -> usize {
        self.index
    }

    pub fn files(&self) -> &[PathBuf] {
        &self.files
    }

    pub fn current(&self) -> Option<&Path> {
        self.files.get(self.index).map(|p| p.as_path())
    }

    /// The file `offset` steps away, wrapping. `peek(0)` is [`Self::current`].
    pub fn peek(&self, offset: isize) -> Option<&Path> {
        let n = self.files.len();
        if n == 0 {
            return None;
        }
        let n_i = n as isize;
        let i = ((self.index as isize + offset) % n_i + n_i) % n_i;
        self.files.get(i as usize).map(|p| p.as_path())
    }

    /// Step by `offset` (wrapping) and return the new current file. `None`
    /// when there is nowhere to go — an empty list, or a single file.
    pub fn step(&mut self, offset: isize) -> Option<&Path> {
        if self.files.len() <= 1 {
            return None;
        }
        let n = self.files.len() as isize;
        self.index = (((self.index as isize + offset) % n + n) % n) as usize;
        self.current()
    }

    pub fn next_file(&mut self) -> Option<&Path> {
        self.step(1)
    }

    pub fn prev_file(&mut self) -> Option<&Path> {
        self.step(-1)
    }

    /// Jump to the first entry (`gg`). `None` if already there.
    pub fn first(&mut self) -> Option<&Path> {
        if self.files.is_empty() || self.index == 0 {
            return None;
        }
        self.index = 0;
        self.current()
    }

    /// Jump to the last entry (`G`). `None` if already there.
    pub fn last(&mut self) -> Option<&Path> {
        let last = self.files.len().checked_sub(1)?;
        if self.index == last {
            return None;
        }
        self.index = last;
        self.current()
    }

    /// Re-point at `path` (after a rename), keeping the list otherwise intact.
    ///
    /// A path that is not a member **joins** the list at its sorted position
    /// rather than triggering a rebuild. The rebuild is what this used to do,
    /// and it was a `read_dir` on the event loop for the one thing it is
    /// certainly not needed for: the name the user just typed is the only entry
    /// that changed, and it is right here.
    pub fn rebind(&mut self, path: &Path) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(i) = self.files.iter().position(|p| p == &path) {
            self.index = i;
            return;
        }
        self.index = self.place(path, self.index);
    }

    /// A rename: the current entry leaves the listing under its old name and
    /// rejoins it under the new one, still selected. Two edits to a list that is
    /// already in hand — no directory read, which is the whole point.
    pub fn replace_current(&mut self, path: &Path) {
        if self.index < self.files.len() {
            self.files.remove(self.index);
            self.changes += 1;
        }
        self.rebind(path);
    }

    /// Drop the current entry (after a trash) and land on what takes its
    /// place: the next file, or the previous one when the list ends here.
    pub fn remove_current(&mut self) -> Option<&Path> {
        if self.files.is_empty() {
            return None;
        }
        self.files.remove(self.index);
        self.changes += 1;
        if self.index >= self.files.len() {
            self.index = self.files.len().saturating_sub(1);
        }
        self.current()
    }

    /// Re-insert `path` at its sorted position and select it (trash undo).
    pub fn insert(&mut self, path: &Path) {
        self.rebind(path);
    }

    /// Put back a file that was taken out at `at` (a trash undone) and select
    /// it: at `at` again in a list whose order is not ours, clamped to its
    /// length, and where its name sorts in a folder listing.
    pub fn restore(&mut self, path: &Path, at: usize) {
        if !self.given {
            self.rebind(path);
            return;
        }
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if let Some(i) = self.files.iter().position(|p| p == &path) {
            self.index = i;
            return;
        }
        let at = at.min(self.files.len());
        self.files.insert(at, path);
        self.changes += 1;
        self.index = at;
    }

    /// Fold a file that has just appeared in the folder into the list, at its
    /// sorted position, **without moving off what is on screen** — a save is
    /// not a navigation, so `→` afterwards goes to whatever was next before,
    /// unless the new file now sits between here and there.
    ///
    /// `true` when it was not already a member. Not openable, or in another
    /// folder, is the caller's question: this indexes what it is given.
    pub fn add(&mut self, path: &Path) -> bool {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if self.files.iter().any(|p| p == &path) {
            return false;
        }
        // The selection is a position in a list that is about to grow, so it
        // is held by *identity* across the sort rather than by number — the
        // one thing an index cannot survive is an insertion before it.
        let current = self.files.get(self.index).cloned();
        self.place(path, self.index + 1);
        if let Some(current) = current {
            self.index = self
                .files
                .iter()
                .position(|p| p == &current)
                .unwrap_or(self.index);
        }
        true
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn dir_with(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("tempdir");
        for n in names {
            std::fs::write(dir.path().join(n), b"x").expect("write");
        }
        dir
    }

    fn names(paths: &[PathBuf]) -> Vec<String> {
        paths
            .iter()
            .map(|p| {
                p.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect()
    }

    #[test]
    fn listing_is_case_insensitive_alphabetical_like_yazi() {
        let dir = dir_with(&["b.png", "A.png", "a.png", "C.png"]);
        assert_eq!(
            names(&list(dir.path())),
            vec!["A.png", "a.png", "b.png", "C.png"]
        );
    }

    /// The sort no longer goes through `compare_names` — it sorts by the key
    /// `compare_names` is *made of*, so the two have to be pinned together or
    /// the documented order and the delivered order can drift apart. Includes
    /// the case tiebreak (`A` before `a`, which byte order gives and case
    /// folding does not) and names whose lowercase is a different length in
    /// bytes than the original (`İ` folds to two code points, `ẞ` to one that
    /// is shorter), where a naive fold-and-truncate would disagree.
    #[test]
    fn the_cached_sort_key_orders_exactly_as_compare_names_does() {
        let names = [
            "A.png",
            "a.png",
            "B.png",
            "b.png",
            "Ärger.png",
            "ärger.png",
            "Zebra.png",
            "zebra.png",
            "İstanbul.png",
            "istanbul.png",
            "STRASSE.png",
            "STRAẞE.png",
            "straße.png",
            "img10.png",
            "img9.png",
            "",
            "_.png",
            "0.png",
        ];
        for a in names {
            for b in names {
                assert_eq!(
                    sort_key(a).cmp(&sort_key(b)),
                    compare_names(a, b),
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    /// Case-insensitive first, raw bytes only as the tiebreak: `B` sorts after
    /// `a` (folding wins over ASCII byte order), and `A` before `a` (the
    /// tiebreak, since folding calls them equal).
    #[test]
    fn case_folding_wins_and_raw_bytes_break_the_tie() {
        let dir = dir_with(&["a.png", "A.png", "B.png", "b.png"]);
        assert_eq!(
            names(&list(dir.path())),
            vec!["A.png", "a.png", "B.png", "b.png"]
        );
        // Unicode folds too — `Ärger` and `ärger` land adjacent, in raw-byte
        // order, after the ASCII letters their folded form sorts behind.
        let dir = dir_with(&["ärger.png", "Ärger.png", "z.png", "b.png"]);
        assert_eq!(
            names(&list(dir.path())),
            vec!["b.png", "z.png", "Ärger.png", "ärger.png"]
        );
    }

    /// Yazi's "alphabetical" is *not* natural sort — 10 before 9 — and the
    /// viewer must agree with it or the two cursors drift apart.
    #[test]
    fn ordering_is_alphabetical_not_natural() {
        let dir = dir_with(&["img9.png", "img10.png", "img1.png"]);
        assert_eq!(
            names(&list(dir.path())),
            vec!["img1.png", "img10.png", "img9.png"]
        );
    }

    #[test]
    fn unopenable_dotfiles_and_directories_are_excluded() {
        let dir = dir_with(&["a.png", "notes.txt", ".hidden.png", "b.mp4", "c.pdf"]);
        std::fs::create_dir(dir.path().join("sub")).expect("mkdir");
        std::fs::write(dir.path().join("sub/inner.png"), b"x").expect("write");
        assert_eq!(names(&list(dir.path())), vec!["a.png", "b.mp4", "c.pdf"]);
    }

    #[test]
    fn the_opened_file_is_a_member_even_with_an_unknown_extension() {
        let dir = dir_with(&["a.png", "mystery.blob", "z.png"]);
        let s = Siblings::for_file(&dir.path().join("mystery.blob"));
        assert_eq!(names(s.files()), vec!["a.png", "mystery.blob", "z.png"]);
        assert_eq!(s.index(), 1);
    }

    /// A save writes a file into a folder that was listed once, when it was
    /// opened. The new file has to join that listing where a fresh one would
    /// have put it — and `photo-v1.png`, saved from `photo.png`, sorts
    /// *before* the file it came out of, which is the case that would move the
    /// picture on screen if the index were kept as a number.
    #[test]
    fn a_saved_file_joins_the_listing_without_moving_off_the_current_one() {
        let dir = dir_with(&["b.png", "photo.png"]);
        let mut s = Siblings::for_file(&dir.path().join("photo.png"));
        assert_eq!(s.index(), 1);
        let saved = dir.path().join("photo-v1.png");
        std::fs::write(&saved, b"x").expect("write");
        assert!(s.add(&saved));
        assert_eq!(names(s.files()), vec!["b.png", "photo-v1.png", "photo.png"]);
        assert_eq!(
            s.current().and_then(|p| p.file_name()).unwrap_or_default(),
            "photo.png"
        );
        // And it is now what `←` reaches, which is the whole point.
        assert_eq!(
            s.peek(-1).and_then(|p| p.file_name()).unwrap_or_default(),
            "photo-v1.png"
        );
    }

    /// An overwrite writes a name that is already in the listing, and a page
    /// set's second export writes forty of them: adding twice must not double
    /// the folder.
    /// delightfile's listing is walked in delightfile's order, less what does
    /// not open here, and what joins or changes its name stays beside the file
    /// on screen: there is no order to sort it into.
    #[test]
    fn a_given_listing_keeps_its_own_order() {
        let tmp = dir_with(&["a.png", "b.png", "c.png", "notes.txt"]);
        let dir = tmp.path().canonicalize().unwrap();
        let rows = dir.join("rows");
        let listing = ["c.png", "notes.txt", "a.png", "b.png"]
            .map(|name| format!("{}\0", dir.join(name).display()))
            .concat();
        std::fs::write(&rows, listing).unwrap();

        assert_eq!(given_rows(&rows, &dir.join("elsewhere.png")), None);
        assert_eq!(given_rows(&dir.join("gone"), &dir.join("a.png")), None);
        let files = given_rows(&rows, &dir.join("a.png")).unwrap();
        assert_eq!(names(&files), ["c.png", "a.png", "b.png"]);

        let mut s = Siblings::single(&dir.join("a.png"));
        s.adopt_given(files);
        assert_eq!(s.index(), 1);
        std::fs::write(dir.join("a-v2.png"), b"x").unwrap();
        assert!(s.add(&dir.join("a-v2.png")));
        assert_eq!(names(s.files()), ["c.png", "a.png", "a-v2.png", "b.png"]);
        assert_eq!(s.current(), Some(dir.join("a.png").as_path()));

        s.replace_current(&dir.join("zebra.png"));
        assert_eq!(names(s.files())[1], "zebra.png");
        s.remove_current();
        s.insert(&dir.join("zebra.png"));
        assert_eq!(
            names(s.files()),
            ["c.png", "zebra.png", "a-v2.png", "b.png"]
        );
    }

    /// Files named on the command line are walked as given: their order, the
    /// one with an extension the folder scan would skip included. The arrows,
    /// the jumps and the counter go over exactly them, and a save joins beside
    /// the file on screen.
    #[test]
    fn an_explicit_listing_keeps_its_order_and_every_member() {
        let tmp = dir_with(&["a.jpg", "b.png", "c.pdf", "notes.txt", "z.png"]);
        let dir = tmp.path().canonicalize().unwrap();
        let named = ["c.pdf", "notes.txt", "a.jpg", "b.png"].map(|n| dir.join(n));
        let mut s = Siblings::single(&named[0]);
        s.adopt_given(named.to_vec());
        assert_eq!(names(s.files()), ["c.pdf", "notes.txt", "a.jpg", "b.png"]);
        // The counter reads index + 1 of len.
        assert_eq!((s.index(), s.len()), (0, 4));

        assert_eq!(s.next_file().map(file_name), Some("notes.txt".into()));
        assert_eq!(s.peek(2).map(file_name), Some("b.png".into()));
        assert_eq!(s.peek(-1).map(file_name), Some("c.pdf".into()));
        assert_eq!(s.step(5).map(file_name), Some("a.jpg".into()));
        assert_eq!(s.last().map(file_name), Some("b.png".into()));
        assert_eq!((s.index(), s.len()), (3, 4));
        assert!(s.last().is_none(), "already last");
        assert_eq!(s.first().map(file_name), Some("c.pdf".into()));
        assert!(s.first().is_none(), "already first");
        assert_eq!(s.prev_file().map(file_name), Some("b.png".into()));

        // On `a.jpg`, a save of it lands right after it, not where it sorts.
        s.prev_file();
        assert_eq!(s.current().map(file_name), Some("a.jpg".into()));
        std::fs::write(dir.join("a-v1.jpg"), b"x").unwrap();
        assert!(s.add(&dir.join("a-v1.jpg")));
        assert_eq!(
            names(s.files()),
            ["c.pdf", "notes.txt", "a.jpg", "a-v1.jpg", "b.png"]
        );
        assert_eq!((s.index(), s.len()), (2, 5));
        // A trash takes it out of the listing and lands on what follows.
        assert_eq!(s.remove_current().map(file_name), Some("a-v1.jpg".into()));
        assert_eq!(
            names(s.files()),
            ["c.pdf", "notes.txt", "a-v1.jpg", "b.png"]
        );
    }

    /// The opened row can be a link, or in a folder reached through one.
    #[cfg(unix)]
    #[test]
    fn a_given_listing_finds_the_opened_file_through_links() {
        let tmp = dir_with(&["a.png", "b.png"]);
        let dir = tmp.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(dir.join("a.png"), dir.join("link.png")).unwrap();
        let other = tempfile::tempdir().unwrap();
        let through = other.path().join("folder");
        std::os::unix::fs::symlink(&dir, &through).unwrap();
        let rows = dir.join("rows");
        let listing = ["link.png", "b.png"]
            .map(|name| format!("{}\0", through.join(name).display()))
            .concat();
        std::fs::write(&rows, listing).unwrap();
        assert_eq!(
            given_rows(&rows, &dir.join("a.png")).unwrap(),
            [dir.join("a.png"), dir.join("b.png")]
        );
    }

    #[test]
    fn adding_a_file_that_is_already_indexed_changes_nothing() {
        let dir = dir_with(&["a.png", "b.png"]);
        let mut s = Siblings::for_file(&dir.path().join("a.png"));
        assert!(!s.add(&dir.path().join("b.png")));
        assert_eq!(names(s.files()), vec!["a.png", "b.png"]);
        assert_eq!(s.index(), 0);
    }

    /// M10's additions are indexed, and the RAW half of the list is the same
    /// ten extensions the classifier decides a TIFF-shaped RAW by. Two lists
    /// of camera formats that could disagree is a `.nef` that opens from the
    /// command line and is invisible to `←`/`→`.
    #[test]
    fn the_m10_extensions_are_all_indexed() {
        for ext in crate::raw::RAW_EXTENSIONS {
            assert!(
                OPENABLE_EXTENSIONS.contains(ext),
                "{ext} classifies as RAW but is not indexed"
            );
        }
        for name in [
            "a.jxl", "a.exr", "a.hdr", "logo.ai", "shot.CR3", "shot.dng", "clip.mts", "clip.mxf",
            "clip.y4m", "tone.ac3", "tone.caf",
        ] {
            assert!(is_openable(Path::new(name)), "{name}");
        }
        assert!(!is_openable(Path::new("notes.txt")));
        assert!(!is_openable(Path::new("archive.cbz")));
    }

    /// The same rule for M11's meshes, and the same reason: `model::sniff`
    /// routes four extensions and the index has to name every one of them or a
    /// `.3mf` opens from yazi and cannot be arrowed away from.
    #[test]
    fn the_m11_model_extensions_are_all_indexed() {
        for ext in crate::model::MODEL_EXTENSIONS {
            assert!(
                OPENABLE_EXTENSIONS.contains(ext),
                "{ext} classifies as a model but is not indexed"
            );
        }
        for name in ["part.stl", "part.STL", "part.obj", "part.ply", "part.3mf"] {
            assert!(is_openable(Path::new(name)), "{name}");
        }
    }

    /// M14's three, which are indexed for the mesh extensions' reason — a
    /// `.gcode` beside an `.stl` in a project folder is exactly the file the
    /// arrow keys are for.
    #[test]
    fn the_m14_gcode_extensions_are_all_indexed() {
        for ext in crate::gcode::GCODE_EXTENSIONS {
            assert!(
                OPENABLE_EXTENSIONS.contains(ext),
                "{ext} classifies as a toolpath but is not indexed"
            );
        }
        for name in ["part.gcode", "part.GCODE", "part.gco", "part.g"] {
            assert!(is_openable(Path::new(name)), "{name}");
        }
    }

    /// M13's three, and the two the milestone deliberately left out — a
    /// `.woff` that arrowed past would be a file the viewer said nothing
    /// about, where one that is simply not indexed is a file it does not open.
    #[test]
    fn the_m13_font_extensions_are_indexed_and_the_web_wrappers_are_not() {
        for name in ["Caveat.ttf", "Inter.OTF", "system.ttc"] {
            assert!(is_openable(Path::new(name)), "{name}");
        }
        assert!(!is_openable(Path::new("Inter.woff")));
        assert!(!is_openable(Path::new("Inter.woff2")));
    }

    #[test]
    fn prev_and_next_wrap_around() {
        let dir = dir_with(&["a.png", "b.png", "c.png"]);
        let mut s = Siblings::for_file(&dir.path().join("a.png"));
        assert_eq!(s.index(), 0);
        // Backwards off the front lands on the last file.
        assert_eq!(s.prev_file().map(file_name), Some("c.png".to_string()));
        assert_eq!(s.next_file().map(file_name), Some("a.png".to_string()));
        s.next_file();
        s.next_file();
        assert_eq!(s.index(), 2);
        // Forwards off the end lands on the first.
        assert_eq!(s.next_file().map(file_name), Some("a.png".to_string()));
    }

    #[test]
    fn peek_wraps_without_moving() {
        let dir = dir_with(&["a.png", "b.png", "c.png"]);
        let s = Siblings::for_file(&dir.path().join("a.png"));
        assert_eq!(s.peek(0).map(file_name), Some("a.png".to_string()));
        assert_eq!(s.peek(1).map(file_name), Some("b.png".to_string()));
        assert_eq!(s.peek(-1).map(file_name), Some("c.png".to_string()));
        assert_eq!(s.peek(4).map(file_name), Some("b.png".to_string()));
        assert_eq!(s.index(), 0, "peek must not move the cursor");
    }

    #[test]
    fn a_lone_file_has_nowhere_to_go() {
        let dir = dir_with(&["only.png"]);
        let mut s = Siblings::for_file(&dir.path().join("only.png"));
        assert_eq!(s.len(), 1);
        assert!(s.next_file().is_none());
        assert!(s.prev_file().is_none());
        assert!(s.first().is_none());
        assert!(s.last().is_none());
        assert_eq!(s.peek(1).map(file_name), Some("only.png".to_string()));
    }

    #[test]
    fn first_and_last_jump_and_report_no_move() {
        let dir = dir_with(&["a.png", "b.png", "c.png"]);
        let mut s = Siblings::for_file(&dir.path().join("b.png"));
        assert_eq!(s.last().map(file_name), Some("c.png".to_string()));
        assert!(s.last().is_none(), "already last");
        assert_eq!(s.first().map(file_name), Some("a.png".to_string()));
        assert!(s.first().is_none(), "already first");
    }

    #[test]
    fn removing_the_last_entry_falls_back_to_its_predecessor() {
        let dir = dir_with(&["a.png", "b.png", "c.png"]);
        let mut s = Siblings::for_file(&dir.path().join("c.png"));
        assert_eq!(s.remove_current().map(file_name), Some("b.png".to_string()));
        assert_eq!(s.len(), 2);
        // …and re-inserting puts it back in sorted position, selected.
        s.insert(&dir.path().join("c.png"));
        assert_eq!(s.index(), 2);
        assert_eq!(names(s.files()), vec!["a.png", "b.png", "c.png"]);
    }

    #[test]
    fn removing_from_the_middle_lands_on_the_next_file() {
        let dir = dir_with(&["a.png", "b.png", "c.png"]);
        let mut s = Siblings::for_file(&dir.path().join("b.png"));
        assert_eq!(s.remove_current().map(file_name), Some("c.png".to_string()));
    }

    /// `rebind` selects a name that is not in the list by *adding* it — it no
    /// longer re-reads the directory, so the name it left behind is still there.
    /// A rename wants both halves, which is what `replace_current` is for.
    #[test]
    fn rebind_adds_a_name_it_does_not_know_without_reading_the_directory() {
        let dir = dir_with(&["a.png", "b.png"]);
        let mut s = Siblings::for_file(&dir.path().join("a.png"));
        std::fs::rename(dir.path().join("a.png"), dir.path().join("z.png")).expect("rename");
        s.rebind(&dir.path().join("z.png"));
        assert_eq!(s.current().map(file_name), Some("z.png".to_string()));
        assert_eq!(names(s.files()), vec!["a.png", "b.png", "z.png"]);
    }

    /// A rename, as the app performs it: the old name goes, the new one takes
    /// its sorted place, and it is what is on screen afterwards.
    #[test]
    fn replace_current_swaps_one_name_for_another_and_stays_on_it() {
        let dir = dir_with(&["a.png", "b.png", "m.png"]);
        let mut s = Siblings::for_file(&dir.path().join("m.png"));
        assert_eq!(s.index(), 2);
        std::fs::rename(dir.path().join("m.png"), dir.path().join("aa.png")).expect("rename");
        s.replace_current(&dir.path().join("aa.png"));
        assert_eq!(names(s.files()), vec!["a.png", "aa.png", "b.png"]);
        assert_eq!(s.current().map(file_name), Some("aa.png".to_string()));
    }

    /// The listing lands from the scan worker while a one-file session is
    /// already on screen: the file that is showing stays showing, and `←`/`→`
    /// start working. The index it lands on is the one a synchronous
    /// `for_file` would have produced.
    #[test]
    fn an_adopted_listing_keeps_the_file_on_screen_current() {
        let dir = dir_with(&["a.png", "m.png", "z.png"]);
        let opened = dir.path().join("m.png");
        let mut s = Siblings::single(&opened);
        assert_eq!(s.len(), 1);
        assert!(s.next_file().is_none(), "nowhere to go before the listing");

        s.adopt(list(dir.path()));
        assert_eq!(names(s.files()), vec!["a.png", "m.png", "z.png"]);
        assert_eq!(s.index(), Siblings::for_file(&opened).index());
        assert_eq!(s.current().map(file_name), Some("m.png".to_string()));
        assert_eq!(s.next_file().map(file_name), Some("z.png".to_string()));
    }

    /// A listing the current file is not in still has to contain it — the same
    /// rule `for_file` follows, and the case is the same one: it opened, so it
    /// is openable, whatever its extension says.
    #[test]
    fn an_adopted_listing_makes_room_for_a_current_file_it_did_not_see() {
        let dir = dir_with(&["a.png", "mystery.blob", "z.png"]);
        let opened = dir.path().join("mystery.blob");
        let mut s = Siblings::single(&opened);
        s.adopt(list(dir.path()));
        assert_eq!(names(s.files()), vec!["a.png", "mystery.blob", "z.png"]);
        assert_eq!(s.index(), 1);
    }

    /// An empty listing, and a listing that lands on an empty session: neither
    /// is worth losing what is on screen over.
    #[test]
    fn adopting_never_takes_the_current_file_away() {
        let dir = dir_with(&["only.png"]);
        let opened = dir.path().join("only.png");
        let mut s = Siblings::single(&opened);
        s.adopt(Vec::new());
        assert_eq!(names(s.files()), vec!["only.png"]);
        assert_eq!(s.current().map(file_name), Some("only.png".to_string()));

        let mut empty = Siblings::empty();
        empty.adopt(list(dir.path()));
        assert!(empty.is_empty(), "a blank window has no file to anchor on");
    }

    /// A fresh listing that lost the file on screen keeps it current, and
    /// taking it out later (once it has been left) keeps whatever is current
    /// then. The current file itself is never removed this way.
    #[test]
    fn a_vanished_file_stays_current_until_it_is_taken_out() {
        let dir = dir_with(&["a.png", "m.png", "z.png"]);
        let opened = dir.path().join("m.png");
        let mut s = Siblings::single(&opened);
        s.adopt(list(dir.path()));
        assert!(!s.is_given());
        std::fs::remove_file(&opened).unwrap();
        s.adopt(list(dir.path()));
        assert_eq!(names(s.files()), vec!["a.png", "m.png", "z.png"]);
        assert_eq!(s.current().map(file_name), Some("m.png".to_string()));
        assert!(!s.remove(&opened), "not while it is on screen");

        s.next_file();
        assert!(s.remove(&opened));
        assert_eq!(names(s.files()), vec!["a.png", "z.png"]);
        assert_eq!(s.current().map(file_name), Some("z.png".to_string()));
        assert!(!s.remove(&opened), "already gone");
    }

    /// A trashed file put back in a given list goes where it was taken out,
    /// clamped to the list; in a folder listing it goes where its name sorts.
    /// Each is a change made in hand.
    #[test]
    fn a_restored_file_goes_back_where_it_was_taken_out() {
        let dir = dir_with(&["a.png", "b.png", "c.png"]);
        let [a, b, c] = ["a.png", "b.png", "c.png"].map(|n| dir.path().join(n));
        let mut s = Siblings::single(&a);
        s.adopt_given(vec![c.clone(), a.clone(), b.clone()]);
        assert_eq!(s.changes(), 0, "a listing is not a change in hand");
        s.last();
        s.remove_current();
        s.restore(&b, 2);
        assert_eq!(names(s.files()), vec!["c.png", "a.png", "b.png"]);
        assert_eq!(s.current().map(file_name), Some("b.png".to_string()));
        assert_eq!(s.changes(), 2);

        s.restore(&a, 0);
        assert_eq!(s.files().len(), 3, "a member is only selected");
        assert_eq!(s.current().map(file_name), Some("a.png".to_string()));
        s.remove_current();
        s.restore(&a, 7);
        assert_eq!(names(s.files()), vec!["c.png", "b.png", "a.png"], "clamped");

        let mut s = Siblings::single(&b);
        s.adopt(list(dir.path()));
        s.remove_current();
        s.restore(&b, 0);
        assert_eq!(names(s.files()), vec!["a.png", "b.png", "c.png"], "sorted");
        assert_eq!(s.current().map(file_name), Some("b.png".to_string()));
    }

    fn file_name(p: &Path) -> String {
        p.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
}
