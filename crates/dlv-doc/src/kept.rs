//! Screenshots kept for a day.
//!
//! A screenshot piped into the viewer is a picture nobody has saved, and
//! closing its window used to be the end of it: the pixels and everything
//! drawn on them. It is kept here instead, marks and all, for [`KEEP`], so it
//! can be opened again as it was left.
//!
//! **Where.** `$XDG_CACHE_HOME/delightviewer/screenshots/<name>/`
//! (`~/.cache/…` when the variable is unset): the picture under its own
//! timestamped name, and its annotations beside it in `marks.json`. One folder
//! each, so the viewer's folder walk finds one file. The rest of its edit, the
//! grade, the crop and the turn, is in the edit store like any other still's
//! (`crate::store`), whose entry for it holds no annotations.
//!
//! **For how long.** A day since the picture or its marks last changed. The
//! sweep leaves alone one that is open in a window ([`hold`]).

use std::fs::File;
use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::edit::Annot;

pub const KEEP: Duration = Duration::from_secs(24 * 60 * 60);

const MARKS: &str = "marks.json";

/// The folder they are all in, or `None` with no home to keep anything in.
pub fn root() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    let cache =
        absolute("XDG_CACHE_HOME").or_else(|| absolute("HOME").map(|h| h.join(".cache")))?;
    Some(cache.join("delightviewer").join("screenshots"))
}

/// Put `bytes` away under `root` as `<stem>.<ext>`, and say where.
pub fn keep(root: &Path, stem: &str, ext: &str, bytes: &[u8]) -> Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let mut dirs = std::fs::DirBuilder::new();
    dirs.mode(0o700);
    dirs.recursive(true).create(root)?;
    dirs.recursive(false);
    // Two in the same second have the same name.
    for n in 1..100 {
        let stem = match n {
            1 => stem.to_string(),
            n => format!("{stem}-{n}"),
        };
        let dir = root.join(&stem);
        match dirs.create(&dir) {
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            made => made?,
        }
        let path = dir.join(format!("{stem}.{ext}"));
        std::fs::write(&path, bytes)?;
        return Ok(path);
    }
    Err(Error::new(ErrorKind::AlreadyExists, "no free name"))
}

/// Is `path` one of the pictures kept under `root`?
pub fn is_kept(root: &Path, path: &Path) -> bool {
    path.parent().and_then(Path::parent) == Some(root)
}

/// Keep the sweep off `path` for as long as what this returns is held.
pub fn hold(path: &Path) -> Option<File> {
    let dir = File::open(path.parent()?).ok()?;
    dir.try_lock_shared().ok()?;
    Some(dir)
}

/// What was drawn on `path`. Nothing, when nothing readable says otherwise.
/// Written and read as an edit store entry's annotations are.
pub fn load_marks(path: &Path) -> Vec<Annot> {
    std::fs::read_to_string(path.with_file_name(MARKS))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .map(crate::store::annots_from_json)
        .unwrap_or_default()
}

pub fn save_marks(path: &Path, marks: &[Annot]) -> Result<()> {
    let text = serde_json::to_string(&crate::store::annots_to_json(marks)).map_err(Error::other)?;
    crate::store::write_atomic(&path.with_file_name(MARKS), &text)
}

/// Throw away what is older than [`KEEP`] at `now`.
pub fn sweep(root: &Path, now: SystemTime) {
    let Ok(folders) = std::fs::read_dir(root) else {
        return;
    };
    for dir in folders.flatten().map(|f| f.path()) {
        let Ok(files) = std::fs::read_dir(&dir) else {
            continue;
        };
        let files: Vec<PathBuf> = files.flatten().map(|f| f.path()).collect();
        let fresh = files.iter().chain([&dir]).any(|f| {
            f.metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|at| now.duration_since(at).unwrap_or_default() < KEEP)
        });
        let open = File::open(&dir).is_ok_and(|d| d.try_lock().is_err());
        if fresh || open {
            continue;
        }
        for picture in files.iter().filter(|f| crate::siblings::is_openable(f)) {
            let _ = crate::store::remove(picture);
        }
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            log::warn!("{}: {e}", dir.display());
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::edit::{AnnotOp, Point, Rect, Style};

    #[test]
    fn a_shot_comes_back_with_its_marks() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("shots");
        let path = keep(&root, "shot", "png", b"pixels").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"pixels");
        assert!(is_kept(&root, &path));
        assert!(!is_kept(&root, Path::new("/pics/a.png")));
        assert!(load_marks(&path).is_empty());

        let style = Style::default();
        let marks = vec![
            Annot::always(AnnotOp::Arrow {
                from: Point { x: 1.5, y: 2.25 },
                to: Point { x: 30.1, y: 40.7 },
                style,
            }),
            Annot::always(AnnotOp::Text {
                at: Point { x: 3.0, y: 4.0 },
                text: "two\nlines — “quoted”".to_string(),
                color: style.color,
                size: 22.4,
            }),
            Annot::always(AnnotOp::Pixelate {
                rect: Rect {
                    x0: 0.1,
                    y0: 0.2,
                    x1: 9.3,
                    y1: 8.4,
                },
                block: 6.0,
                angle: 0.3,
            }),
        ];
        save_marks(&path, &marks).unwrap();
        assert_eq!(load_marks(&path), marks);

        // Something else in the file is no marks, not a failure to open.
        std::fs::write(path.with_file_name(MARKS), "{").unwrap();
        assert!(load_marks(&path).is_empty());
    }

    #[test]
    fn two_in_one_second_are_two() {
        let tmp = tempfile::tempdir().unwrap();
        let a = keep(tmp.path(), "shot", "png", b"a").unwrap();
        let b = keep(tmp.path(), "shot", "png", b"b").unwrap();
        assert_ne!(a, b);
        assert_eq!(std::fs::read(a).unwrap(), b"a");
        assert_eq!(std::fs::read(b).unwrap(), b"b");
    }

    #[test]
    fn the_sweep_takes_yesterdays_and_leaves_an_open_one() {
        let tmp = tempfile::tempdir().unwrap();
        // Not openable, so the sweep has no entry to look for in the store.
        let left = keep(tmp.path(), "left", "bin", b"x").unwrap();
        let open = keep(tmp.path(), "open", "bin", b"x").unwrap();
        let held = hold(&open);
        assert!(held.is_some());

        let now = SystemTime::now();
        sweep(tmp.path(), now + KEEP / 2);
        assert!(left.exists() && open.exists());
        sweep(tmp.path(), now + KEEP * 2);
        assert!(!left.exists() && open.exists());
        drop(held);
        sweep(tmp.path(), now + KEEP * 2);
        assert!(!open.exists());
    }
}
