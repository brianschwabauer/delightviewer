//! The corruption harness: every parser the app hands an untrusted file to,
//! fed mutated copies of real and synthetic files.
//!
//! It is a fuzzer that runs under plain `cargo test`. A seeded xorshift picks
//! a seed file and one to three mutations (a truncation, flipped bits, a field
//! overwritten with a boundary value, a span duplicated or deleted, and for
//! text a number swapped for a hostile one), and the target runs on a worker
//! thread under `catch_unwind` and a deadline. Every allocation in the test
//! binary goes through [`guard`], which refuses one past 1 GiB or a total past
//! 3 GiB. A case passes when the target returns at all, `Ok` or `Err`;
//! a panic, a hang or a refused allocation fails it, and the failure names
//! the case seed so it can be run again alone.
//!
//! `DLV_CORRUPT_ITERS` sets the cases per target (the default keeps the
//! harness to seconds), `DLV_CORRUPT_SEED` moves the whole run to another
//! seed, and `DLV_CORRUPT_REPLAY=0x…` runs the one case with that seed.
//!
//! pdfium and ffmpeg are never fed a mutated file: they are C, and a crash
//! inside them would take the test binary down with it.

#![allow(clippy::unwrap_used)]

use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use crate::classify::Family;

/// The allocation guard: a global allocator for the test build that refuses
/// any one allocation past 1 GiB and any total past 3 GiB live, by returning
/// null — which aborts with Rust's own "memory allocation failed" message.
/// Before it does, it prints the harness case running on that thread.
mod guard {
    #![allow(unsafe_code)]

    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

    const MAX_ONE: usize = 1 << 30;
    const MAX_LIVE: usize = 3 << 30;

    static LIVE: AtomicUsize = AtomicUsize::new(0);

    thread_local! {
        /// The label of the case running on this thread, borrowed from the
        /// worker that set it.
        static CASE: Cell<(*const u8, usize)> = const { Cell::new((std::ptr::null(), 0)) };
        static TRIPPED: Cell<bool> = const { Cell::new(false) };
    }

    pub(super) struct Guard;

    #[global_allocator]
    static GUARD: Guard = Guard;

    /// Name the case this thread is running, or none. The string must live
    /// until it is cleared.
    pub(super) fn set_case(label: Option<&str>) {
        let raw = label.map_or((std::ptr::null(), 0), |l| (l.as_ptr(), l.len()));
        let _ = CASE.try_with(|c| c.set(raw));
        let _ = TRIPPED.try_with(|t| t.set(false));
    }

    /// Did this thread have an allocation refused since [`set_case`]?
    pub(super) fn tripped() -> bool {
        TRIPPED.try_with(Cell::get).unwrap_or(false)
    }

    /// Account for `grow` more bytes in an allocation of `size`.
    fn admit(size: usize, grow: usize) -> bool {
        if size > MAX_ONE {
            refuse(size, b"more than 1 GiB in one allocation");
            return false;
        }
        if LIVE.fetch_add(grow, Relaxed) + grow > MAX_LIVE {
            LIVE.fetch_sub(grow, Relaxed);
            refuse(size, b"more than 3 GiB live");
            return false;
        }
        true
    }

    /// Say what was refused and in which case. Nothing here allocates: the
    /// number is formatted on the stack and stderr is unbuffered.
    fn refuse(size: usize, why: &[u8]) {
        let _ = TRIPPED.try_with(|t| t.set(true));
        let mut digits = [0u8; 20];
        let mut at = digits.len();
        let mut n = size;
        loop {
            at -= 1;
            digits[at] = b'0' + (n % 10) as u8;
            n /= 10;
            if n == 0 {
                break;
            }
        }
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(b"allocation guard: refused ");
        let _ = err.write_all(&digits[at..]);
        let _ = err.write_all(b" bytes (");
        let _ = err.write_all(why);
        let _ = err.write_all(b") in ");
        let (ptr, len) = CASE.try_with(Cell::get).unwrap_or((std::ptr::null(), 0));
        if ptr.is_null() {
            let _ = err.write_all(b"no harness case");
        } else {
            // SAFETY: `set_case` stores a live string's pointer and length,
            // and the worker clears it before the string is dropped.
            let label = unsafe { std::slice::from_raw_parts(ptr, len) };
            let _ = err.write_all(label);
        }
        let _ = err.write_all(b"\n");
    }

    // SAFETY: every call is forwarded to `System` unchanged; the guard only
    // counts bytes and declines some requests by returning null, which the
    // `GlobalAlloc` contract allows.
    unsafe impl GlobalAlloc for Guard {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if !admit(layout.size(), layout.size()) {
                return std::ptr::null_mut();
            }
            let p = unsafe { System.alloc(layout) };
            if p.is_null() {
                LIVE.fetch_sub(layout.size(), Relaxed);
            }
            p
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            if !admit(layout.size(), layout.size()) {
                return std::ptr::null_mut();
            }
            let p = unsafe { System.alloc_zeroed(layout) };
            if p.is_null() {
                LIVE.fetch_sub(layout.size(), Relaxed);
            }
            p
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) };
            LIVE.fetch_sub(layout.size(), Relaxed);
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            let old = layout.size();
            let grow = new_size.saturating_sub(old);
            if !admit(new_size, grow) {
                return std::ptr::null_mut();
            }
            let p = unsafe { System.realloc(ptr, layout, new_size) };
            if p.is_null() {
                LIVE.fetch_sub(grow, Relaxed);
            } else if new_size < old {
                LIVE.fetch_sub(old - new_size, Relaxed);
            }
            p
        }
    }
}

// ── The generator ──────────────────────────────────────────────────────────

/// xorshift64*: small, fast and the same on every machine.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        Rng(mix(seed) | 1)
    }

    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    /// A number in `0..n`, or 0 when `n` is 0.
    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

/// splitmix64's finalizer: spreads nearby seeds far apart.
fn mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// FNV-1a, so each target's cases come from its own stretch of seeds.
fn name_hash(name: &str) -> u64 {
    name.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ b as u64).wrapping_mul(0x100_0000_01b3)
    })
}

// ── Mutations ──────────────────────────────────────────────────────────────

/// The numbers a text format least expects where a number goes.
const HOSTILE_NUMBERS: [&str; 5] = ["0", "-1", "1e30", "nan", "18446744073709551615"];

/// Apply one random mutation to `bytes`, saying what it was.
fn mutate(rng: &mut Rng, bytes: &mut Vec<u8>, text: bool, limit: usize) -> String {
    let len = bytes.len();
    let kinds = if text { 7 } else { 6 };
    match rng.below(kinds) {
        0 => {
            let at = rng.below(len + 1);
            bytes.truncate(at);
            format!("truncate to {at}")
        }
        1 => {
            let n = 1 + rng.below(8);
            for _ in 0..n {
                if !bytes.is_empty() {
                    let at = rng.below(bytes.len());
                    bytes[at] ^= 1 << rng.below(8);
                }
            }
            format!("flip {n} bits")
        }
        2 => {
            let n = 1 + rng.below(4);
            for _ in 0..n {
                if !bytes.is_empty() {
                    let at = rng.below(bytes.len());
                    bytes[at] = rng.next() as u8;
                }
            }
            format!("randomize {n} bytes")
        }
        3 => {
            let width = [2usize, 4, 8][rng.below(3)];
            if len < width {
                return "field: too short".into();
            }
            let at = rng.below(len / width) * width;
            let values = [
                0u64,
                1,
                (1u64 << (width * 8 - 1)) - 1,
                if width == 8 {
                    u64::MAX
                } else {
                    (1u64 << (width * 8)) - 1
                },
                len as u64 - 1,
                len as u64 + 1,
            ];
            let value = values[rng.below(values.len())];
            let big = rng.below(2) == 1;
            let raw = if big {
                value.to_be_bytes()[8 - width..].to_vec()
            } else {
                value.to_le_bytes()[..width].to_vec()
            };
            bytes[at..at + width].copy_from_slice(&raw);
            format!(
                "field {width}B at {at} = {value:#x} {}",
                if big { "be" } else { "le" }
            )
        }
        4 => {
            if len == 0 || len >= limit {
                return "duplicate: skipped".into();
            }
            let from = rng.below(len);
            let span = 1 + rng.below((len - from).min(4096));
            let to = rng.below(len + 1);
            let copy = bytes[from..from + span].to_vec();
            bytes.splice(to..to, copy);
            format!("duplicate {span} from {from} to {to}")
        }
        5 => {
            if len == 0 {
                return "delete: empty".into();
            }
            let from = rng.below(len);
            let span = 1 + rng.below((len - from).min(4096));
            bytes.drain(from..from + span);
            format!("delete {span} at {from}")
        }
        _ => {
            let numbers = number_tokens(bytes);
            if numbers.is_empty() {
                return "number: none".into();
            }
            let (from, to) = numbers[rng.below(numbers.len())];
            let with = HOSTILE_NUMBERS[rng.below(HOSTILE_NUMBERS.len())];
            bytes.splice(from..to, with.bytes());
            format!("number at {from} = {with}")
        }
    }
}

/// Where the numbers are in a text: runs of digits, with a sign, a point and
/// an exponent.
fn number_tokens(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let start = i;
        if (bytes[i] == b'-' || bytes[i] == b'+')
            && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
        {
            i += 1;
        }
        if bytes[i].is_ascii_digit() {
            while i < bytes.len()
                && (bytes[i].is_ascii_digit() || matches!(bytes[i], b'.' | b'e' | b'E'))
            {
                i += 1;
            }
            out.push((start, i));
        } else {
            i = start + 1;
        }
    }
    out
}

// ── Running cases ──────────────────────────────────────────────────────────

/// One input a target starts from.
struct Seed {
    /// The file name it is written under, which is also what routes it.
    name: String,
    bytes: Vec<u8>,
    text: bool,
}

fn seed(name: &str, bytes: Vec<u8>) -> Seed {
    Seed {
        name: name.into(),
        bytes,
        text: false,
    }
}

fn text_seed(name: &str, bytes: impl Into<Vec<u8>>) -> Seed {
    Seed {
        name: name.into(),
        bytes: bytes.into(),
        text: true,
    }
}

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// What a target is handed: the mutated bytes, and the file they were
/// written to in the target's own folder.
struct Case<'a> {
    name: &'a str,
    bytes: &'a [u8],
    path: &'a Path,
    dir: &'a Path,
}

/// How long one case may take before it counts as a hang.
const DEADLINE: Duration = Duration::from_secs(10);

/// The default base seed. Any other is as good; this one is fixed so the
/// default run is the same run every time.
const BASE_SEED: u64 = 0x646c_765f_6675_7a7a;

fn env_u64(name: &str) -> Option<u64> {
    let raw = std::env::var(name).ok()?;
    let raw = raw.trim();
    match raw.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => raw.parse().ok(),
    }
}

/// What one case came to. `Returned(true)` is the target's main entry point
/// accepting the input; `false` is an ordinary error, which passes too.
enum Outcome {
    Returned(bool),
    Panicked(String),
    Guarded,
}

/// Run `iters` mutated cases of `seeds` through `run`, and fail with every
/// case that panicked, hung or tripped the allocation guard.
///
/// `setup` prepares the target's folder and returns the seeds; it gets the
/// folder so a seed can name files in it.
fn fuzz(
    target: &str,
    default_iters: usize,
    setup: impl FnOnce(&Path) -> Vec<Seed>,
    run: fn(&Case) -> bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let seeds = setup(dir.path());
    assert!(!seeds.is_empty());
    let iters = env_u64("DLV_CORRUPT_ITERS").map_or(default_iters, |n| n as usize);
    let base = env_u64("DLV_CORRUPT_SEED").unwrap_or(BASE_SEED);
    let replay = env_u64("DLV_CORRUPT_REPLAY");

    // The cases: each seed once as it is, then the mutations.
    let mut cases: Vec<(String, usize, Vec<u8>)> = Vec::new();
    if replay.is_none() {
        for (i, s) in seeds.iter().enumerate() {
            cases.push((
                format!("{target}: {} unmutated", s.name),
                i,
                s.bytes.clone(),
            ));
        }
    }
    let case_seeds: Vec<u64> = match replay {
        Some(seed) => vec![seed],
        None => (0..iters as u64)
            .map(|i| mix(base ^ name_hash(target)).wrapping_add(i))
            .collect(),
    };

    let (jobs, inbox) = mpsc::channel::<(String, usize, Vec<u8>)>();
    let (answers, outcomes) = mpsc::channel::<Outcome>();
    let folder = dir.path().to_path_buf();
    let names: Vec<String> = seeds.iter().map(|s| s.name.clone()).collect();
    std::thread::Builder::new()
        .name(format!("corrupt-{target}"))
        .spawn(move || {
            for (label, which, bytes) in inbox {
                let name = &names[which];
                let path = folder.join(name);
                if std::fs::write(&path, &bytes).is_err() {
                    let _ = answers.send(Outcome::Panicked("could not write the case".into()));
                    continue;
                }
                let case = Case {
                    name,
                    bytes: &bytes,
                    path: &path,
                    dir: &folder,
                };
                guard::set_case(Some(&label));
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&case)));
                let tripped = guard::tripped();
                guard::set_case(None);
                let outcome = match caught {
                    Err(payload) => Outcome::Panicked(
                        payload
                            .downcast_ref::<&str>()
                            .map(|s| s.to_string())
                            .or_else(|| payload.downcast_ref::<String>().cloned())
                            .unwrap_or_else(|| "a panic with no message".into()),
                    ),
                    Ok(_) if tripped => Outcome::Guarded,
                    Ok(accepted) => Outcome::Returned(accepted),
                };
                if answers.send(outcome).is_err() {
                    return;
                }
            }
        })
        .unwrap();

    let started = std::time::Instant::now();
    let mut failures: Vec<String> = Vec::new();
    let (mut ran, mut accepted) = (0usize, 0usize);
    let mut run_one = |label: String, which: usize, bytes: Vec<u8>| -> bool {
        ran += 1;
        let unmutated = label.ends_with(" unmutated");
        jobs.send((label.clone(), which, bytes)).unwrap();
        match outcomes.recv_timeout(DEADLINE) {
            Ok(Outcome::Returned(true)) => {
                accepted += 1;
                true
            }
            // A seed the target turns down would make every case built
            // from it a test of the first check only.
            Ok(Outcome::Returned(false)) if unmutated => {
                failures.push(format!("the seed was not accepted\n    in {label}"));
                true
            }
            Ok(Outcome::Returned(false)) => true,
            Ok(Outcome::Panicked(why)) => {
                failures.push(format!("panic: {why}\n    in {label}"));
                true
            }
            Ok(Outcome::Guarded) => {
                failures.push(format!("allocation guard tripped\n    in {label}"));
                true
            }
            Err(_) => {
                failures.push(format!("hang: no answer in {DEADLINE:?}\n    in {label}"));
                false
            }
        }
    };
    let mut alive = true;
    for (label, which, bytes) in cases {
        alive = alive && run_one(label, which, bytes);
    }
    for case_seed in case_seeds {
        if !alive {
            break;
        }
        let mut rng = Rng::new(case_seed);
        let which = rng.below(seeds.len());
        let s = &seeds[which];
        let mut bytes = s.bytes.clone();
        let limit = s.bytes.len() * 4 + (1 << 20);
        let steps = 1 + rng.below(3);
        let what: Vec<String> = (0..steps)
            .map(|_| mutate(&mut rng, &mut bytes, s.text, limit))
            .collect();
        let label = format!(
            "{target} case {case_seed:#018x} on {}: {} — replay with \
             DLV_CORRUPT_REPLAY={case_seed:#x} cargo test -p dlv-doc corrupt::{target}",
            s.name,
            what.join("; ")
        );
        alive = run_one(label, which, bytes);
    }
    eprintln!(
        "corrupt::{target}: {ran} cases ({accepted} accepted) in {:.1}s",
        started.elapsed().as_secs_f32()
    );
    if !failures.is_empty() {
        let shown: Vec<&str> = failures.iter().take(30).map(String::as_str).collect();
        panic!(
            "{} of the {target} cases failed:\n  {}",
            failures.len(),
            shown.join("\n  ")
        );
    }
}

// ── Seeds ──────────────────────────────────────────────────────────────────

/// The small fixtures this repo's own code (or the image crate behind it)
/// parses. The large ones and the audio/video ones are left out: they would
/// only slow the run, or reach ffmpeg.
fn image_fixtures() -> Vec<Seed> {
    [
        "a-red-800x600.png",
        "e-green-640x960.png",
        "f-anim-10f.gif",
        "g-anim-8f.png",
        "h-anim-12f.webp",
        "p-anim-alpha-6f.gif",
        "p-anim-alpha-6f.png",
    ]
    .iter()
    .map(|name| seed(name, fixture(name)))
    .collect()
}

/// The synthetic RAWs and EXIF-bearing JPEGs the unit tests build, every
/// one of them with a picture to show.
fn synthetic_raws() -> Vec<Seed> {
    use crate::raw::tests::{cr3, jpeg, jpeg_with_orientation, raf, tiff_raw};
    let (big, small) = (jpeg(48, 32), jpeg(8, 6));
    vec![
        seed("shot.nef", tiff_raw(1, &big, &small)),
        seed("turned.dng", tiff_raw(6, &jpeg(40, 30), &small)),
        seed("shot.cr3", cr3(&big, &small)),
        seed("shot.raf", raf(&big)),
        seed("turned.jpg", jpeg_with_orientation(16, 12, 6)),
        seed("camera.jpg", crate::exifcarry::tests::camera_jpeg(24, 16)),
    ]
}

/// [`synthetic_raws`], and the two synthetic files with metadata and no
/// picture: a CR2 holding only its sensor data, and a bare EXIF TIFF.
fn synthetic_exif() -> Vec<Seed> {
    let mut seeds = synthetic_raws();
    seeds.push(seed(
        "camera.cr2",
        crate::cr2::tests::cr2_file(&crate::cr2::tests::Spec::default()),
    ));
    seeds.push(seed("camera.tif", crate::exifcarry::tests::camera_tiff()));
    seeds
}

/// A small ASCII STL: one tetrahedron.
fn ascii_stl() -> Vec<u8> {
    let tris = [
        ([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], [0.0, 1.0, 0.0]),
        ([0.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]),
        ([0.0, 0.0, 0.0], [0.0, 0.0, 1.0], [1.0, 0.0, 0.0]),
        ([1.0, 0.0, 0.0], [0.0, 0.0, 1.0], [0.0, 1.0, 0.0]),
    ];
    let mut s = String::from("solid tetra\n");
    for (a, b, c) in tris {
        s.push_str("facet normal 0 0 0\n outer loop\n");
        for p in [a, b, c] {
            s.push_str(&format!("  vertex {} {} {}\n", p[0], p[1], p[2]));
        }
        s.push_str(" endloop\nendfacet\n");
    }
    s.push_str("endsolid tetra\n");
    s.into_bytes()
}

/// A binary little-endian PLY: a square of two triangles with normals, and a
/// stray element nothing reads.
fn binary_ply() -> Vec<u8> {
    let mut out = b"ply\nformat binary_little_endian 1.0\n\
        element vertex 4\nproperty float x\nproperty float y\nproperty float z\n\
        property float nx\nproperty float ny\nproperty float nz\n\
        element face 2\nproperty list uchar int vertex_indices\n\
        element extra 1\nproperty short value\nend_header\n"
        .to_vec();
    for p in [
        [0.0f32, 0.0, 0.0],
        [1.0, 0.0, 0.0],
        [1.0, 1.0, 0.0],
        [0.0, 1.0, 0.0],
    ] {
        for v in p.iter().chain(&[0.0, 0.0, 1.0]) {
            out.extend_from_slice(&v.to_le_bytes());
        }
    }
    for face in [[0i32, 1, 2], [0, 2, 3]] {
        out.push(3);
        for i in face {
            out.extend_from_slice(&i.to_le_bytes());
        }
    }
    out.extend_from_slice(&7i16.to_le_bytes());
    out
}

/// A zip holding one stored (uncompressed) entry, so text mutations reach
/// the XML inside it directly.
pub(crate) fn stored_zip(name: &str, data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"PK\x03\x04");
    out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&0u32.to_le_bytes()); // crc, unchecked here
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(data);
    let central = out.len();
    out.extend_from_slice(b"PK\x01\x02");
    out.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&[0; 8]); // extra, comment, disk, internal attrs
    out.extend_from_slice(&0u32.to_le_bytes()); // external attrs
    out.extend_from_slice(&0u32.to_le_bytes()); // local header offset
    out.extend_from_slice(name.as_bytes());
    let size = out.len() - central;
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0]);
    out.extend_from_slice(&(size as u32).to_le_bytes());
    out.extend_from_slice(&(central as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

/// A 3MF with one object placed twice, stored rather than deflated.
fn stored_3mf() -> Vec<u8> {
    let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<model unit="millimeter" xmlns="http://schemas.microsoft.com/3dmanufacturing/core/2015/02">
 <resources>
  <object id="1" type="model"><mesh>
   <vertices>
    <vertex x="0" y="0" z="0"/><vertex x="10" y="0" z="0"/>
    <vertex x="0" y="10" z="0"/><vertex x="0" y="0" z="10"/>
   </vertices>
   <triangles>
    <triangle v1="0" v2="2" v3="1"/><triangle v1="0" v2="1" v3="3"/>
    <triangle v1="0" v2="3" v3="2"/><triangle v1="1" v2="2" v3="3"/>
   </triangles>
  </mesh></object>
 </resources>
 <build>
  <item objectid="1"/>
  <item objectid="1" transform="1 0 0 0 1 0 0 0 1 20 0 0"/>
 </build>
</model>"#;
    stored_zip("3D/3dmodel.model", xml.as_bytes())
}

/// gzip around `data`, for an `.svgz`. The trailer's checksum is left zero:
/// nothing here checks it.
fn gzip(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    out.extend(miniz_oxide::deflate::compress_to_vec(data, 6));
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// An SVG that reaches for images every way an `<image>` can.
fn svg_with_images() -> Vec<u8> {
    let png = fixture("a-red-800x600.png");
    let nested = r#"<svg xmlns="http://www.w3.org/2000/svg" width="4" height="4"><rect width="4" height="4" fill="blue"/></svg>"#;
    format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="40" height="30" viewBox="0 0 40 30">
<rect x="1" y="1" width="38" height="28" fill="#c33" stroke="black" stroke-width="2"/>
<image x="0" y="0" width="10" height="10" href="data:image/png;base64,{}"/>
<image x="10" y="0" width="10" height="10" href="data:image/svg+xml;base64,{}"/>
<image x="20" y="0" width="10" height="10" xlink:href="pic.png"/>
<image x="30" y="0" width="10" height="10" href="inner.svg"/>
<image x="0" y="10" width="10" height="10" href="../outside.png"/>
<image x="10" y="10" width="10" height="10" href="/dev/zero"/>
<text x="2" y="28" font-size="6">label 12</text>
</svg>"##,
        base64(&png),
        base64(nested.as_bytes())
    )
    .into_bytes()
}

/// Standard base64, padded, for the data URLs above.
fn base64(bytes: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

// ── Targets ────────────────────────────────────────────────────────────────

/// Load the system font database before any deadline runs: its first walk
/// of `/usr/share/fonts` is seconds on a loaded machine, and belongs to the
/// process rather than to whichever case happens to come first.
fn warm_fonts() {
    let _ = crate::vector::svg::fonts();
    let _ = crate::vector::svg::bold_sans();
}

/// The family the head says, for a target that must stay off ffmpeg.
fn family_of(path: &Path) -> Family {
    crate::classify::sniff(&crate::classify::head(path), path)
}

#[test]
fn classify() {
    fuzz(
        "classify",
        150,
        |_| {
            let mut seeds = image_fixtures();
            seeds.extend(synthetic_exif());
            for name in [
                "o-detail.svg",
                "z-tetra.obj",
                "za-pyramid.ply",
                "zd-orca-3l.gcode",
            ] {
                seeds.push(text_seed(name, fixture(name)));
            }
            for name in [
                "y-cube-20mm.stl",
                "zb-plate.3mf",
                "n-doc-3p.pdf",
                "j-still.avif",
            ] {
                seeds.push(seed(name, fixture(name)));
            }
            seeds.push(seed("hand.ttf", crate::signature::HAND_FONT.to_vec()));
            seeds
        },
        |c| {
            // An unrecognized head goes to ffmpeg's probe, and a JPEG XL to
            // ffmpeg's demuxers, so those two stop at the sniff.
            !matches!(family_of(c.path), Family::Unknown | Family::Jxl)
                && crate::classify(c.path).is_ok()
        },
    );
}

#[test]
fn still_and_raw_preview() {
    fuzz(
        "still_and_raw_preview",
        120,
        |_| {
            let mut seeds = image_fixtures();
            seeds.extend(synthetic_raws());
            // Tagged stills, so mutations reach the profile through a decode.
            seeds.push(seed("zo-p3-patches.png", fixture("zo-p3-patches.png")));
            seeds.push(seed(
                "zp-adobe-patches.jpg",
                fixture("zp-adobe-patches.jpg"),
            ));
            seeds
        },
        |c| {
            // The families decoded through ffmpeg are left out, and so is an
            // unrecognized head, which goes to ffmpeg's probe.
            let _ = crate::raw::preview(c.path).map(|p| p.orientation());
            let family = family_of(c.path);
            !family.decoded_by_ffmpeg()
                && family != Family::Unknown
                && crate::decode_still(c.path).is_ok()
        },
    );
}

/// The ICC profile parser, on its own and through a conversion, seeded with
/// a synthetic v4 Display P3 profile and a v2 one with a curve table.
#[test]
fn icc_profiles() {
    fuzz(
        "icc_profiles",
        300,
        |_| {
            use crate::icc::tests::{p3_profile, profile, TestCurve};
            let adobe = [
                [0.6097, 0.2053, 0.1492],
                [0.3111, 0.6257, 0.0632],
                [0.0195, 0.0609, 0.7446],
            ];
            vec![
                seed("p3.icc", p3_profile()),
                seed("table.icc", profile(adobe, TestCurve::SrgbTable, "Table")),
                seed("gamma.icc", profile(adobe, TestCurve::Gamma(2.2), "Gamma")),
            ]
        },
        |c| {
            let Ok(profile) = crate::icc::parse(c.bytes) else {
                return false;
            };
            let mut pixels: Vec<u8> = (0..=255u8).flat_map(|v| [v, 255 - v, v / 3, 200]).collect();
            profile.to_srgb(&mut pixels);
            let _ = profile.is_srgb();
            true
        },
    );
}

#[test]
fn cr2_develop() {
    fuzz(
        "cr2_develop",
        150,
        |_| {
            use crate::cr2::tests::{cr2_file, Spec};
            vec![
                seed("camera.cr2", cr2_file(&Spec::default())),
                seed(
                    "other.cr2",
                    cr2_file(&Spec {
                        model_id: 0x8000_0250,
                        model: "Canon EOS 7D",
                        ..Spec::default()
                    }),
                ),
            ]
        },
        |c| {
            let Ok(raw) = crate::rawdev::decode_cancellable(c.path, &|| false) else {
                return false;
            };
            !crate::rawdev::develop_neutral(&raw).is_empty()
        },
    );
}

#[test]
fn exif_and_metadata() {
    fuzz(
        "exif_and_metadata",
        250,
        |_| {
            let mut seeds = synthetic_exif();
            seeds.push(seed("a-red.png", fixture("a-red-800x600.png")));
            seeds.push(seed("hand.ttf", crate::signature::HAND_FONT.to_vec()));
            seeds
        },
        |c| {
            let cheap = crate::meta::Meta::read_cheap(c.path);
            // `false`: an unrecognized container is not probed with ffmpeg.
            let rich = crate::meta::RichMeta::read(c.path, cheap.family, false);
            let mut meta = cheap.with_doc(None, Some((64, 48)), None);
            meta.merge(rich);
            let _ = crate::still::read_orientation(c.path);
            let _ = crate::exifcarry::carried(&mut Cursor::new(c.bytes), 64, 48);
            !meta.format.is_empty()
        },
    );
}

#[test]
fn models() {
    fuzz(
        "models",
        400,
        |_| {
            vec![
                seed("y-cube-20mm.stl", fixture("y-cube-20mm.stl")),
                text_seed("tetra.stl", ascii_stl()),
                text_seed("z-tetra.obj", fixture("z-tetra.obj")),
                text_seed("za-pyramid.ply", fixture("za-pyramid.ply")),
                seed("square.ply", binary_ply()),
                seed("zb-plate.3mf", fixture("zb-plate.3mf")),
                text_seed("twice.3mf", stored_3mf()),
            ]
        },
        |c| {
            let Ok(scene) = crate::model::load_scene(c.path) else {
                return false;
            };
            let _ = scene.bounds();
            if let Some(mesh) = scene.mesh() {
                let _ = mesh.stats();
            }
            true
        },
    );
}

#[test]
fn gcode() {
    fuzz(
        "gcode",
        200,
        |_| {
            vec![
                text_seed("zd-orca-3l.gcode", fixture("zd-orca-3l.gcode")),
                text_seed("zc-print-24l.gcode", fixture("zc-print-24l.gcode")),
                text_seed("sample.gcode", crate::gcode::tests::sample()),
            ]
        },
        |c| {
            let path = crate::gcode::parse(&String::from_utf8_lossy(c.bytes));
            let total = path.total_us();
            let _ = (
                path.bounds(),
                path.layer_height_mm(),
                path.layer_fractions(),
            );
            for us in [-1, 0, total / 3, total, total.saturating_add(1)] {
                let _ = (path.at_us(us), path.layer_at_us(us));
            }
            for layer in 0..path.layer_count().min(64) {
                let _ = path.layer_start_us(layer);
            }
            let _ = crate::meta::Meta::naming(c.path).with_gcode(&path);
            !path.extrusions.is_empty()
        },
    );
}

#[test]
fn font_specimen() {
    use crate::vector::VectorDoc;
    fuzz(
        "font_specimen",
        40,
        |_| {
            warm_fonts();
            vec![seed("hand.ttf", crate::signature::HAND_FONT.to_vec())]
        },
        |c| {
            let _ = crate::vector::font::facts_from_bytes(c.bytes);
            crate::vector::font::FontDoc::open(c.path)
                .and_then(|doc| doc.render(0, 96, 64))
                .is_ok()
        },
    );
}

#[test]
fn svg() {
    use crate::vector::VectorDoc;
    fuzz(
        "svg",
        250,
        |dir| {
            warm_fonts();
            // The neighbors the drawing's hrefs name: one inside its folder
            // and one outside, which must not be reached.
            let inside = dir.join("pics");
            std::fs::create_dir_all(&inside).unwrap();
            std::fs::write(inside.join("pic.png"), fixture("e-green-640x960.png")).unwrap();
            std::fs::write(dir.join("pics/inner.svg"), fixture("o-detail.svg")).unwrap();
            std::fs::write(dir.join("outside.png"), fixture("a-red-800x600.png")).unwrap();
            vec![
                text_seed("o-detail.svg", fixture("o-detail.svg")),
                seed("o-detail.svgz", gzip(&fixture("o-detail.svg"))),
                text_seed("pics/images.svg", svg_with_images()),
            ]
        },
        |c| {
            crate::vector::svg::SvgDoc::open(c.path)
                .and_then(|doc| doc.render(0, 48, 40))
                .is_ok()
        },
    );
}

#[test]
fn signatures() {
    fuzz(
        "signatures",
        400,
        |_| {
            use crate::edit::Point;
            let strokes = vec![
                (0..20)
                    .map(|i| Point::new(i as f32 * 3.0, (i as f32 * 0.7).sin() * 10.0))
                    .collect::<Vec<_>>(),
                vec![
                    Point::new(5.0, 5.0),
                    Point::new(40.0, 12.0),
                    Point::new(52.5, 3.25),
                ],
            ];
            let drawn = crate::signature::Signature::drawn("Ada L.", &strokes).unwrap();
            let typed = crate::signature::Signature::typed("Ada Lovelace").unwrap();
            vec![
                text_seed("drawn.sig", drawn.to_text()),
                text_seed("typed.sig", typed.to_text()),
            ]
        },
        |c| {
            use crate::edit::{Point, Rect};
            let Ok(sig) = crate::signature::Signature::parse(&String::from_utf8_lossy(c.bytes))
            else {
                return false;
            };
            let rect = Rect {
                x0: 10.0,
                y0: 10.0,
                x1: 210.0,
                y1: 60.0,
            };
            let _ = sig.ink.strokes_in(rect, 0.3);
            let _ = sig.fit_into(rect);
            let _ = sig.rect_at(Point::new(4.0, 4.0), 30.0);
            let _ = sig.to_text();
            true
        },
    );
}

#[test]
fn edit_store_and_kept_marks() {
    fuzz(
        "edit_store_and_kept_marks",
        300,
        |_| {
            warm_fonts();
            use crate::edit::{Annot, AnnotOp, EditDoc, Point, Rect, Style};
            use crate::store::{Entry, StoredEdit, StoredLook};
            let mut doc = EditDoc {
                crop: Some(Rect {
                    x0: 1.0,
                    y0: 2.0,
                    x1: 14.0,
                    y1: 10.0,
                }),
                straighten: 3.5,
                ..EditDoc::default()
            };
            doc.grade.exposure = 0.4;
            let entry = Entry {
                version: 3,
                path: PathBuf::from("/pics/a.png"),
                saved_at: 1_700_000_000,
                edit: StoredEdit::from_doc(&doc),
            };
            let style = Style::default();
            let marks = vec![
                Annot::always(AnnotOp::Arrow {
                    from: Point { x: 1.5, y: 2.25 },
                    to: Point { x: 12.1, y: 9.7 },
                    style,
                }),
                Annot::always(AnnotOp::Text {
                    at: Point { x: 3.0, y: 4.0 },
                    text: "two\nlines".to_string(),
                    color: style.color,
                    size: 6.0,
                }),
                Annot::always(AnnotOp::Pixelate {
                    rect: Rect {
                        x0: 0.1,
                        y0: 0.2,
                        x1: 9.3,
                        y1: 8.4,
                    },
                    block: 3.0,
                    angle: 0.3,
                }),
            ];
            vec![
                text_seed("entry.json", entry.to_json()),
                text_seed("look.json", StoredLook::default().to_json()),
                text_seed("marks.json", serde_json::to_string(&marks).unwrap()),
            ]
        },
        |c| {
            use crate::edit::EditDoc;
            use crate::store::{Entry, SourceKind, StoredLook};
            let (w, h) = (16u32, 12u32);
            let rgba = vec![128u8; (w * h * 4) as usize];
            let mut doc = EditDoc::default();
            let text = String::from_utf8_lossy(c.bytes);
            let mut read = false;
            if let Some(entry) = Entry::from_json(&text) {
                entry.edit.apply_for(&mut doc, SourceKind::Srgb, (w, h));
                read = true;
            }
            if let Some(look) = StoredLook::from_json(&text) {
                doc.grade = look.grade;
                doc.finish = look.finish;
                read = true;
            }
            if c.name == "marks.json" {
                doc.annots = crate::kept::load_marks(&c.dir.join("shot.png"));
                read = !doc.annots.is_empty();
            }
            crate::save::bake(w, h, &rgba, crate::Orientation::Normal, &doc).is_ok() && read
        },
    );
}

#[test]
fn delightfile_rows() {
    fuzz(
        "delightfile_rows",
        400,
        |dir| {
            let mut rows = Vec::new();
            for name in ["a.png", "b.jpg", "c.txt", "d.svg"] {
                std::fs::write(dir.join(name), b"x").unwrap();
                rows.extend_from_slice(dir.join(name).as_os_str().as_encoded_bytes());
                rows.push(0);
            }
            vec![text_seed("rows", rows)]
        },
        |c| {
            let at = c.dir.canonicalize().unwrap().join("b.jpg");
            crate::siblings::given_rows(c.path, &at).is_some()
        },
    );
}
