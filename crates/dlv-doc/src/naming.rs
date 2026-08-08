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

/// Strip a trailing `-p<digits>` page suffix from a stem (`doc-p07` → `doc`).
///
/// The page half of [`base_stem`], and it composes with it: a member of a set
/// is `<base>-p<NN>-v<N>`, so the version comes off first and the page second.
pub fn base_page_stem(stem: &str) -> &str {
    let before_digits = stem.trim_end_matches(|c: char| c.is_ascii_digit());
    if before_digits.len() == stem.len() {
        return stem;
    }
    before_digits.strip_suffix("-p").unwrap_or(stem)
}

/// `<base>-p<digits>-v<digits>.<ext>` → how wide the page number is written,
/// and which version it belongs to.
///
/// The width comes back beside the version because a set's members have to
/// agree about it — see [`next_versioned_set`].
fn parse_set_member(name: &str, base: &str, ext: &str) -> Option<(usize, u64)> {
    let rest = name.strip_prefix(base)?.strip_prefix("-p")?;
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return None;
    }
    parse_version(&rest[digits..], "", ext).map(|version| (digits, version))
}

/// The whole of a `pages`-page export, versioned **as a set** (§6 M9).
///
/// One page of a document is a picture and is named like one: `doc-v1.png`,
/// through [`next_versioned`]. *Every* page is a set of pictures, and a set
/// needs two things a single name cannot carry — which page each one is, and
/// that they belong together. So the page goes in as `-pNN`, zero-padded so a
/// plain sort is page order, and **one** version number covers the batch:
/// exporting a three-page document twice gives `doc-p1-v1 … doc-p3-v1` and then
/// `doc-p1-v2 … doc-p3-v2`, never a set whose members disagree about which run
/// they came from.
///
/// **The pad is the directory's, not this export's.** Padding to the width this
/// run's page count needs is right for one run and wrong across two: exporting
/// nine pages and then ten of the same document would write `doc-p9-v1` beside
/// `doc-p10-v2`, and a plain sort — the whole point of the padding — would put
/// `p10` between `p1` and `p2` for the rest of the directory's life. So the
/// widest pad any member of the same base already uses wins, and this run's own
/// page count only ever widens it.
///
/// The version is one past the highest any *member* already carries, so a
/// half-deleted set cannot hand out a name that is still on disk.
pub fn next_versioned_set(
    dir: &Path,
    stem: &str,
    ext: &str,
    pages: usize,
    pending: &[PathBuf],
) -> Vec<PathBuf> {
    let base = base_page_stem(base_stem(stem));
    let mut width = pages.max(1).to_string().len();
    let mut max_n: u64 = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if let Some((w, n)) = parse_set_member(name, base, ext) {
                    width = width.max(w);
                    max_n = max_n.max(n);
                }
            }
        }
    }
    for path in pending {
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if let Some((w, n)) = parse_set_member(name, base, ext) {
                width = width.max(w);
                max_n = max_n.max(n);
            }
        }
    }
    let version = max_n + 1;
    (1..=pages.max(1))
        .map(|page| dir.join(format!("{base}-p{page:0width$}-v{version}.{ext}")))
        .collect()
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

    /// The page suffix comes off the same way the version does, and the two
    /// compose: a member of a set is `<base>-pNN-vN`.
    #[test]
    fn base_page_stem_strips_the_page_number() {
        assert_eq!(base_page_stem("doc-p07"), "doc");
        assert_eq!(base_page_stem("doc"), "doc");
        assert_eq!(base_page_stem("p7"), "p7");
        assert_eq!(base_page_stem("doc-p"), "doc-p");
        assert_eq!(base_page_stem(base_stem("doc-p07-v3")), "doc");
    }

    /// A whole document exported as pictures: one number per page, one version
    /// for the batch, and the batch stepping past whatever is already there.
    #[test]
    fn a_page_set_is_numbered_by_page_and_versioned_together() {
        let dir = scratch();
        let set = next_versioned_set(dir.path(), "doc", "png", 3, &[]);
        assert_eq!(
            set,
            vec![
                dir.path().join("doc-p1-v1.png"),
                dir.path().join("doc-p2-v1.png"),
                dir.path().join("doc-p3-v1.png"),
            ]
        );
        // Zero-padded to the page count's own width, so a plain sort is page
        // order — `p10` must not come between `p1` and `p2`.
        let wide = next_versioned_set(dir.path(), "doc", "png", 12, &[]);
        assert_eq!(wide[0], dir.path().join("doc-p01-v1.png"));
        assert_eq!(wide[9], dir.path().join("doc-p10-v1.png"));

        // The whole set steps past **any** existing member, so a half-deleted
        // batch cannot hand out a name that is still on disk.
        for name in set.iter().filter_map(|p| p.file_name()) {
            std::fs::write(dir.path().join(name), b"").expect("touch");
        }
        std::fs::remove_file(dir.path().join("doc-p2-v1.png")).expect("remove");
        let second = next_versioned_set(dir.path(), "doc", "png", 3, &[]);
        assert_eq!(second[0], dir.path().join("doc-p1-v2.png"));
        assert_eq!(second[2], dir.path().join("doc-p3-v2.png"));
        // A queued batch reserves its version too.
        let third = next_versioned_set(dir.path(), "doc", "png", 3, &second);
        assert_eq!(third[0], dir.path().join("doc-p1-v3.png"));

        // Another extension is another set entirely, and the single-page name
        // is untouched by any of it.
        assert_eq!(
            next_versioned_set(dir.path(), "doc", "jpg", 3, &[])[0],
            dir.path().join("doc-p1-v1.jpg")
        );
        assert_eq!(
            next_versioned(dir.path(), "doc", "png", &[]),
            dir.path().join("doc-v1.png")
        );
        // A name that is already a member goes back to the same base, so
        // exporting the export does not grow `doc-p1-v1-p1-v1`.
        assert_eq!(
            next_versioned_set(dir.path(), "doc-p1-v2", "png", 3, &[])[0],
            dir.path().join("doc-p1-v2.png")
        );
        // One page is still a set of one, numbered `p1`.
        assert_eq!(
            next_versioned_set(dir.path(), "solo", "png", 1, &[]),
            vec![dir.path().join("solo-p1-v1.png")]
        );
    }

    /// The pad belongs to the *directory*, not to the run: a nine-page export
    /// followed by a ten-page one of the same document must still sort as one
    /// coherent shelf of files.
    #[test]
    fn a_second_export_keeps_the_pad_the_first_one_set() {
        let dir = scratch();
        // Ten pages first: two digits, and every later export of this base
        // inherits them.
        let ten = next_versioned_set(dir.path(), "doc", "png", 10, &[]);
        assert_eq!(ten[0], dir.path().join("doc-p01-v1.png"));
        for name in ten.iter().filter_map(|p| p.file_name()) {
            touch(dir.path(), &name.to_string_lossy());
        }
        let nine = next_versioned_set(dir.path(), "doc", "png", 9, &[]);
        assert_eq!(nine[0], dir.path().join("doc-p01-v2.png"));
        assert_eq!(nine[8], dir.path().join("doc-p09-v2.png"));

        // …and the other way round, which is the case that used to split the
        // set: nine pages pad to one digit, so the ten-page run that follows
        // has to widen them and keep them widened.
        let other = scratch();
        let nine = next_versioned_set(other.path(), "doc", "png", 9, &[]);
        assert_eq!(nine[0], other.path().join("doc-p1-v1.png"));
        for name in nine.iter().filter_map(|p| p.file_name()) {
            touch(other.path(), &name.to_string_lossy());
        }
        let ten = next_versioned_set(other.path(), "doc", "png", 10, &[]);
        assert_eq!(ten[0], other.path().join("doc-p01-v2.png"));
        for name in ten.iter().filter_map(|p| p.file_name()) {
            touch(other.path(), &name.to_string_lossy());
        }
        // A third run of nine pages stays at two digits, so `p10` of the second
        // run never sorts between `p1` and `p2` of the third.
        let again = next_versioned_set(other.path(), "doc", "png", 9, &[]);
        assert_eq!(again[0], other.path().join("doc-p01-v3.png"));
        // A queued set counts for the width as well as for the version.
        let queued = next_versioned_set(other.path(), "doc", "jpg", 3, &[]);
        assert_eq!(queued[0], other.path().join("doc-p1-v1.jpg"));
        let wide = vec![other.path().join("doc-p001-v1.jpg")];
        assert_eq!(
            next_versioned_set(other.path(), "doc", "jpg", 3, &wide)[0],
            other.path().join("doc-p001-v2.jpg")
        );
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
