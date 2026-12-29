//! Reuse yazi's preview thumbnail as delightviewer's cold-start placeholder
//! (§4.1).
//!
//! When yazi previews a file it writes a downscaled JPEG into its cache
//! directory under a content-derived name. Opening from yazi therefore means
//! the exact image the user is looking at is already decoded on disk — showing
//! it costs one small JPEG decode instead of a full-resolution one.
//!
//! **This is a version-fragile internal.** The key is reproduced from yazi
//! 26.5.6 (`yazi-plugin/src/utils/cache.rs` → `Utils::file_cache`):
//!
//! ```text
//! hex = format!("{:x}", Twox128 { File::hash(file); skip.hash() })
//! path = <preview.cache_dir>/<hex>
//! ```
//!
//! where `File::hash` feeds the hasher, in order: the URL (a `Url::Regular`
//! enum discriminant followed by `Path`'s own hash), then `cha.len`,
//! `cha.btime`, `cha.ctime`, `cha.mtime`. Everything except the enum
//! discriminant is hashed with std's own `Hash` impls here, so the only thing
//! that can drift is yazi's *structure*, not our transcription of it.
//!
//! **Verified empirically** on 2026-08-05 against the live `/tmp/yazi-1000` of
//! yazi 26.5.6: sweeping ~77k files reproduced 208 existing cache file names
//! exactly, including short ones (yazi's `{:x}` drops leading zeros, so a
//! zero-padded key would have missed those).
//!
//! Every failure — no cache dir, no file, a different yazi — is a miss, never
//! an error. A missed placeholder costs a plain background for one frame.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// yazi's `Url::Regular` is the first variant of its URL enum, so `derive(Hash)`
/// feeds the hasher discriminant 0 as an `isize` before the path itself.
const URL_REGULAR_DISCRIMINANT: isize = 0;

/// yazi's `Twox128`: XXH3-128 driven only through `Hasher::write`, so every
/// `write_u64`/`write_isize` goes through std's default `to_ne_bytes` path.
/// Wrapping it the same way is what makes the digests identical.
#[derive(Default)]
struct Twox128(twox_hash::XxHash3_128);

impl Twox128 {
    fn finish_128(self) -> u128 {
        self.0.finish_128()
    }
}

impl Hasher for Twox128 {
    fn write(&mut self, bytes: &[u8]) {
        self.0.write(bytes)
    }

    fn finish(&self) -> u64 {
        // yazi's wrapper leaves this unreachable too; nothing calls it.
        0
    }
}

/// The cache file yazi would have written for `path`'s preview.
///
/// `skip` is yazi's page/frame index — 0 for a plain image preview. The file
/// may well not exist; [`lookup`] is the call that cares.
pub fn cache_path(path: &Path, skip: usize) -> Option<PathBuf> {
    let dir = cache_dir()?;
    let meta = std::fs::metadata(path).ok()?;
    Some(dir.join(cache_key(path, &meta, skip)))
}

/// Read yazi's cached preview JPEG for `path`, or `None`. Best-effort by
/// construction: a miss is the normal case for a file yazi never previewed.
pub fn lookup(path: &Path) -> Option<Vec<u8>> {
    let cached = cache_path(path, 0)?;
    let bytes = std::fs::read(&cached).ok()?;
    log::debug!("yazi placeholder hit: {}", cached.display());
    Some(bytes)
}

/// The hashed file name, without the directory.
fn cache_key(path: &Path, meta: &std::fs::Metadata, skip: usize) -> String {
    use std::os::unix::fs::MetadataExt;

    let mut h = Twox128::default();

    // --- yazi_fs::File::hash
    URL_REGULAR_DISCRIMINANT.hash(&mut h);
    path.hash(&mut h);
    meta.len().hash(&mut h);
    meta.created().ok().hash(&mut h);
    // yazi builds ctime by hand from the raw stat fields; std has no accessor.
    UNIX_EPOCH
        .checked_add(Duration::new(meta.ctime() as u64, meta.ctime_nsec() as u32))
        .hash(&mut h);
    meta.modified().ok().hash(&mut h);

    // --- the caller's `skip`
    skip.hash(&mut h);

    // yazi formats with `{:x}` and no width, so leading zeros are absent from
    // the file name too. Matching that matters.
    format!("{:x}", h.finish_128())
}

/// `preview.cache_dir` defaults to yazi's temp dir, `$TMPDIR/yazi-$UID`. A
/// user who set an explicit `cache_dir` in `yazi.toml` gets no placeholder —
/// acceptable for a best-effort optimization, and cheap to add later.
fn cache_dir() -> Option<PathBuf> {
    let uid = uid()?;
    let mut dir = std::env::temp_dir();
    dir.push(format!("yazi-{uid}"));
    owned_dir(&dir, uid).then_some(dir)
}

/// Is `dir` a real directory, not a symlink, owned by `uid`? The temp dir is
/// shared, so another user can make `yazi-<uid>` first and fill it with
/// pictures of their choosing.
fn owned_dir(dir: &Path, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.uid() == uid)
}

/// The process's uid, without a libc dependency: `/proc/self` is owned by it.
fn uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata("/proc/self").ok().map(|m| m.uid())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The key must be stable for one file and differ once anything the
    /// hash covers changes — that is the whole contract we rely on.
    #[test]
    fn the_key_is_stable_and_content_sensitive() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("a.png");
        std::fs::write(&path, b"hello").expect("write");
        let meta = std::fs::metadata(&path).expect("metadata");

        let key = cache_key(&path, &meta, 0);
        assert_eq!(key, cache_key(&path, &meta, 0));
        assert_ne!(key, cache_key(&path, &meta, 1), "skip must matter");
        assert!(
            key.len() <= 32 && key.chars().all(|c| c.is_ascii_hexdigit()),
            "unpadded lowercase hex: {key}"
        );

        // A different path with identical bytes is a different key.
        let other = dir.path().join("b.png");
        std::fs::write(&other, b"hello").expect("write");
        let other_meta = std::fs::metadata(&other).expect("metadata");
        assert_ne!(key, cache_key(&other, &other_meta, 0));
    }

    /// Only a real directory of our own is a cache: not a symlink to one, not
    /// a file, and not a directory some other user owns.
    #[test]
    fn the_cache_must_be_our_own_directory() {
        let dir = tempfile::tempdir().expect("tempdir");
        let me = uid().expect("uid");
        assert!(owned_dir(dir.path(), me));
        assert!(!owned_dir(dir.path(), me.wrapping_add(1)));
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(dir.path(), &link).expect("symlink");
        assert!(!owned_dir(&link, me));
        let file = dir.path().join("file");
        std::fs::write(&file, b"x").expect("write");
        assert!(!owned_dir(&file, me));
        assert!(!owned_dir(&dir.path().join("missing"), me));
    }

    /// A file yazi has never previewed simply misses.
    #[test]
    fn an_unknown_file_misses_cleanly() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("never-previewed.png");
        std::fs::write(&path, b"x").expect("write");
        assert!(lookup(&path).is_none());
        assert!(lookup(&dir.path().join("does-not-exist")).is_none());
    }
}
