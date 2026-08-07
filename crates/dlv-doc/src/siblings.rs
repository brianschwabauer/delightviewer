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
//! Membership is decided by extension, which is deliberate: listing a
//! directory of a few thousand files must not open a few thousand files to
//! sniff their magic. Magic-sniffing still happens, but only when a file is
//! actually opened (§4.2) — so the extension list is an *index*, not a
//! decision. The file the viewer was launched with is always a member even if
//! its extension says nothing, because it demonstrably opened.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Extensions the viewer will attempt to open. Cheap first pass only — the
/// real decision is the magic sniff in [`crate::classify`] (§4.2).
pub const OPENABLE_EXTENSIONS: &[&str] = &[
    // stills
    "png", "jpg", "jpeg", "jpe", "jfif", "webp", "gif", "bmp", "tif", "tiff", "avif", "heic",
    "heif", "ico", "qoi", "tga", "pnm", "ppm", "pgm", "pbm", "dds", "ff", // vector / documents
    "svg", "svgz", "pdf", // video
    "mp4", "m4v", "mov", "mkv", "webm", "avi", "wmv", "flv", "mpg", "mpeg", "m2ts", "ts", "ogv",
    "3gp", // audio
    "mp3", "flac", "wav", "ogg", "oga", "opus", "m4a", "aac", "wma", "aiff", "aif", "ape", "mka",
];

/// Is `path`'s extension one the viewer indexes as openable?
pub fn is_openable(path: &Path) -> bool {
    path.extension()
        .map(|e| e.to_string_lossy().to_ascii_lowercase())
        .map(|e| OPENABLE_EXTENSIONS.contains(&e.as_str()))
        .unwrap_or(false)
}

/// Yazi's default order: case-folded name compare, with the raw bytes as a
/// tiebreak so `A.png` and `a.png` get a stable (and reproducible) order
/// instead of whichever `read_dir` happened to yield first.
pub fn compare_names(a: &str, b: &str) -> Ordering {
    let fold = |s: &str| s.to_lowercase();
    match fold(a).cmp(&fold(b)) {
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
    paths.sort_by(|a, b| {
        compare_names(
            &a.file_name().unwrap_or_default().to_string_lossy(),
            &b.file_name().unwrap_or_default().to_string_lossy(),
        )
    });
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
}

impl Siblings {
    /// Build the sibling list around `path`. `path` is always present, even
    /// when its extension is not in [`OPENABLE_EXTENSIONS`] — it opened, so it
    /// is openable, whatever the name claims.
    pub fn for_file(path: &Path) -> Siblings {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let dir = path.parent().unwrap_or(Path::new(".")).to_path_buf();
        let mut files = list(&dir);
        if !files.iter().any(|p| p == &path) {
            files.push(path.clone());
            sort(&mut files);
        }
        let index = files.iter().position(|p| p == &path).unwrap_or(0);
        Siblings { files, index }
    }

    /// No file at all — a bare `delightviewer`, or the folder emptying out
    /// under a run of `d`. Every accessor already answers `None` for it; this
    /// only names the state so callers do not have to fake one with a path
    /// that does not exist.
    pub fn empty() -> Siblings {
        Siblings {
            files: Vec::new(),
            index: 0,
        }
    }

    /// A one-file list, for the degenerate case (no readable directory).
    pub fn single(path: &Path) -> Siblings {
        Siblings {
            files: vec![path.to_path_buf()],
            index: 0,
        }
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
    /// Falls back to a full rebuild when `path` is not a member.
    pub fn rebind(&mut self, path: &Path) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        match self.files.iter().position(|p| p == &path) {
            Some(i) => self.index = i,
            None => *self = Siblings::for_file(&path),
        }
    }

    /// Drop the current entry (after a trash) and land on what takes its
    /// place: the next file, or the previous one when the list ends here.
    pub fn remove_current(&mut self) -> Option<&Path> {
        if self.files.is_empty() {
            return None;
        }
        self.files.remove(self.index);
        if self.index >= self.files.len() {
            self.index = self.files.len().saturating_sub(1);
        }
        self.current()
    }

    /// Re-insert `path` at its sorted position and select it (trash undo).
    pub fn insert(&mut self, path: &Path) {
        let path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        if !self.files.iter().any(|p| p == &path) {
            self.files.push(path.clone());
            sort(&mut self.files);
        }
        self.rebind(&path);
    }
}

#[cfg(test)]
mod tests {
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
            .map(|p| p.file_name().unwrap_or_default().to_string_lossy().into_owned())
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

    #[test]
    fn rebind_follows_a_rename() {
        let dir = dir_with(&["a.png", "b.png"]);
        let mut s = Siblings::for_file(&dir.path().join("a.png"));
        std::fs::rename(dir.path().join("a.png"), dir.path().join("z.png")).expect("rename");
        s.rebind(&dir.path().join("z.png"));
        assert_eq!(s.current().map(file_name), Some("z.png".to_string()));
        assert_eq!(names(s.files()), vec!["b.png", "z.png"]);
    }

    fn file_name(p: &Path) -> String {
        p.file_name().unwrap_or_default().to_string_lossy().into_owned()
    }
}
