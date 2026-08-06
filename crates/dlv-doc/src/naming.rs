//! Versioned output naming (§4.5): every save is `<base>-v<N>.<ext>`; the
//! suffix is recognized and replaced, never stacked; disk is the source of
//! truth for N.
//!
//! **Copied, not depended on.** §4.5 says "`dv_export::naming::next_versioned`
//! used directly", and this is that function — but taking the path dependency
//! for it would pull `dv-export` in, and `dv-export` brings `dv-playback`,
//! `dv-media`, a direct `wgpu` and `ebur128` along with it, to reach sixty
//! lines of string handling that have no dependencies at all. The rule (§2.1)
//! is to share the *heavy* crates; this is the opposite of one. The tests come
//! with it, so a divergence would have to be deliberate.

use std::path::{Path, PathBuf};

/// Strip a trailing `-v<digits>` version suffix from a filename stem,
/// recovering `<base>` (`shot-v3` → `shot`; `shot` → `shot`).
pub fn base_stem(stem: &str) -> &str {
    // The suffix needs the hyphen and at least one digit: `-v` alone or `v3`
    // (no hyphen) is not a suffix.
    let before_digits = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    if before_digits.len() == stem.len() {
        return stem; // no trailing digits
    }
    before_digits.strip_suffix("-v").unwrap_or(stem)
}

/// `<base>-v<digits>.<ext>` (exact `base`, exact `ext`) → the `<digits>`.
fn parse_version(name: &str, base: &str, ext: &str) -> Option<u64> {
    let rest = name.strip_prefix(base)?.strip_prefix("-v")?;
    let (num, e) = rest.split_once('.')?;
    if e != ext || num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    num.parse().ok()
}

/// The next untaken versioned path for `<stem>` (any `-v<N>` on it is stripped
/// first) with `ext` in `dir`: scan the directory on disk for
/// `<base>-v*.<ext>` plus the `pending` outputs of queued jobs, and use max+1
/// (first save = `-v1`).
pub fn next_versioned(dir: &Path, stem: &str, ext: &str, pending: &[PathBuf]) -> PathBuf {
    let base = base_stem(stem);
    let mut max_n: u64 = 0;

    // Disk is the source of truth; an unreadable dir counts as empty.
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if let Some(n) = parse_version(name, base, ext) {
                    max_n = max_n.max(n);
                }
            }
        }
    }

    for path in pending {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if let Some(n) = parse_version(name, base, ext) {
                max_n = max_n.max(n);
            }
        }
    }

    dir.join(format!("{base}-v{}.{ext}", max_n + 1))
}

/// The versioned sibling of `source` with `ext`, which is what `s` writes.
pub fn next_versioned_for(source: &Path, ext: &str, pending: &[PathBuf]) -> PathBuf {
    let dir = source.parent().unwrap_or_else(|| Path::new("."));
    let stem = source
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("untitled");
    next_versioned(dir, stem, ext, pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn touch(dir: &Path, name: &str) {
        std::fs::write(dir.join(name), b"").expect("touch");
    }

    #[test]
    fn base_stem_strips_one_suffix() {
        assert_eq!(base_stem("shot-v3"), "shot");
        assert_eq!(base_stem("shot"), "shot");
        assert_eq!(base_stem("shot-v03"), "shot");
        // Only one suffix comes off; an inner -v3 stays.
        assert_eq!(base_stem("shot-v3-v4"), "shot-v3");
    }

    #[test]
    fn base_stem_requires_hyphen_and_digits() {
        assert_eq!(base_stem("v3"), "v3");
        assert_eq!(base_stem("-v"), "-v");
        assert_eq!(base_stem("shot-v"), "shot-v");
        assert_eq!(base_stem(""), "");
    }

    #[test]
    fn first_save_is_v1() {
        let dir = scratch();
        assert_eq!(
            next_versioned(dir.path(), "shot", "png", &[]),
            dir.path().join("shot-v1.png")
        );
    }

    #[test]
    fn scans_disk_max_plus_one_over_gaps() {
        let dir = scratch();
        touch(dir.path(), "shot-v1.png");
        touch(dir.path(), "shot-v4.png");
        touch(dir.path(), "shot-v2.png");
        assert_eq!(
            next_versioned(dir.path(), "shot", "png", &[]),
            dir.path().join("shot-v5.png")
        );
    }

    #[test]
    fn re_saving_a_versioned_file_never_stacks() {
        let dir = scratch();
        touch(dir.path(), "shot-v1.png");
        touch(dir.path(), "shot-v2.png");
        // Opening shot-v2.png and pressing `s` gives shot-v3.png, not
        // shot-v2-v1.png.
        let source = dir.path().join("shot-v2.png");
        assert_eq!(
            next_versioned_for(&source, "png", &[]),
            dir.path().join("shot-v3.png")
        );
    }

    #[test]
    fn pending_jobs_count() {
        let dir = scratch();
        touch(dir.path(), "shot-v1.png");
        let pending = vec![dir.path().join("shot-v2.png")];
        assert_eq!(
            next_versioned(dir.path(), "shot", "png", &pending),
            dir.path().join("shot-v3.png")
        );
    }

    #[test]
    fn ext_and_base_are_exact() {
        let dir = scratch();
        touch(dir.path(), "shot-v9.jpg"); // wrong ext
        touch(dir.path(), "Shot-v9.png"); // wrong case
        touch(dir.path(), "shotextra-v9.png"); // different base
        touch(dir.path(), "shot-v3-v9.png"); // stacked
        assert_eq!(
            next_versioned(dir.path(), "shot", "png", &[]),
            dir.path().join("shot-v1.png")
        );
    }

    /// Exporting to a different format is versioned per format — a `-v1.avif`
    /// does not make the next PNG a `-v2`.
    #[test]
    fn versions_are_per_extension() {
        let dir = scratch();
        touch(dir.path(), "shot-v1.png");
        touch(dir.path(), "shot-v2.png");
        assert_eq!(
            next_versioned(dir.path(), "shot", "avif", &[]),
            dir.path().join("shot-v1.avif")
        );
    }

    #[test]
    fn an_unreadable_directory_is_empty() {
        let dir = Path::new("/nonexistent-delightviewer-naming-test");
        assert_eq!(
            next_versioned(dir, "shot", "png", &[]),
            dir.join("shot-v1.png")
        );
    }
}
