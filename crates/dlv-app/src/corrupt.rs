//! A small corruption harness for the parsers in this crate that read bytes
//! from outside: the D-Bus message reader and the `keymap.toml` reader.
//!
//! The same scheme as `dlv-doc`'s: a seeded xorshift picks a seed input and
//! one to three mutations, and the target runs on a worker thread under
//! `catch_unwind` and a deadline. A case passes when the target returns; a
//! panic or a hang fails it, named by its case seed. The inputs here are a
//! few hundred bytes, so there is no allocation guard.
//!
//! `DLV_CORRUPT_ITERS` sets the cases per target, `DLV_CORRUPT_SEED` moves
//! the run to another seed, and `DLV_CORRUPT_REPLAY=0x…` runs one case.

#![allow(clippy::unwrap_used)]

use std::sync::mpsc;
use std::time::Duration;

/// How long one case may take before it counts as a hang.
const DEADLINE: Duration = Duration::from_secs(10);

/// The default base seed, fixed so the default run is the same every time.
const BASE_SEED: u64 = 0x646c_765f_6170_7021;

/// The numbers a text format least expects where a number goes.
const HOSTILE_NUMBERS: [&str; 5] = ["0", "-1", "1e30", "nan", "18446744073709551615"];

/// xorshift64*.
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

/// Apply one random mutation to `bytes`, saying what it was.
fn mutate(rng: &mut Rng, bytes: &mut Vec<u8>, text: bool) -> String {
    let len = bytes.len();
    match rng.below(if text { 7 } else { 6 }) {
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
            bytes[at..at + width].copy_from_slice(&value.to_le_bytes()[..width]);
            format!("field {width}B at {at} = {value:#x}")
        }
        4 => {
            if len == 0 || len >= 1 << 20 {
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

/// Where the numbers are in a text.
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

fn env_u64(name: &str) -> Option<u64> {
    let raw = std::env::var(name).ok()?;
    let raw = raw.trim();
    match raw.strip_prefix("0x") {
        Some(hex) => u64::from_str_radix(hex, 16).ok(),
        None => raw.parse().ok(),
    }
}

/// Run the seeds as they are, then `default_iters` mutated cases of them,
/// through `run`, and fail with every case that panicked or hung. `text`
/// says the seeds are text, which adds the number swap.
pub(crate) fn fuzz(
    target: &str,
    default_iters: usize,
    seeds: Vec<Vec<u8>>,
    text: bool,
    run: fn(&[u8]),
) {
    assert!(!seeds.is_empty());
    let iters = env_u64("DLV_CORRUPT_ITERS").map_or(default_iters, |n| n as usize);
    let base = env_u64("DLV_CORRUPT_SEED").unwrap_or(BASE_SEED);
    let replay = env_u64("DLV_CORRUPT_REPLAY");

    let mut cases: Vec<(String, Vec<u8>)> = Vec::new();
    if replay.is_none() {
        for (i, s) in seeds.iter().enumerate() {
            cases.push((format!("{target}: seed {i} unmutated"), s.clone()));
        }
    }
    let case_seeds: Vec<u64> = match replay {
        Some(seed) => vec![seed],
        None => (0..iters as u64)
            .map(|i| mix(base ^ name_hash(target)).wrapping_add(i))
            .collect(),
    };
    for case_seed in case_seeds {
        let mut rng = Rng::new(case_seed);
        let which = rng.below(seeds.len());
        let mut bytes = seeds[which].clone();
        let what: Vec<String> = (0..1 + rng.below(3))
            .map(|_| mutate(&mut rng, &mut bytes, text))
            .collect();
        let label = format!(
            "{target} case {case_seed:#018x} on seed {which}: {} — replay with \
             DLV_CORRUPT_REPLAY={case_seed:#x} cargo test -p dlv-app corrupt_{target}",
            what.join("; ")
        );
        cases.push((label, bytes));
    }

    let (jobs, inbox) = mpsc::channel::<Vec<u8>>();
    let (answers, outcomes) = mpsc::channel::<Result<(), String>>();
    std::thread::Builder::new()
        .name(format!("corrupt-{target}"))
        .spawn(move || {
            for bytes in inbox {
                let caught = std::panic::catch_unwind(|| run(&bytes)).map_err(|payload| {
                    payload
                        .downcast_ref::<&str>()
                        .map(|s| s.to_string())
                        .or_else(|| payload.downcast_ref::<String>().cloned())
                        .unwrap_or_else(|| "a panic with no message".into())
                });
                if answers.send(caught).is_err() {
                    return;
                }
            }
        })
        .unwrap();

    let started = std::time::Instant::now();
    let ran = cases.len();
    let mut failures: Vec<String> = Vec::new();
    for (label, bytes) in cases {
        jobs.send(bytes).unwrap();
        match outcomes.recv_timeout(DEADLINE) {
            Ok(Ok(())) => {}
            Ok(Err(why)) => failures.push(format!("panic: {why}\n    in {label}")),
            Err(_) => {
                failures.push(format!("hang: no answer in {DEADLINE:?}\n    in {label}"));
                break;
            }
        }
    }
    eprintln!(
        "corrupt_{target}: {ran} cases in {:.1}s",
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
