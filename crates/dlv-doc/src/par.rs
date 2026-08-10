//! Row-band parallelism for the bake's per-pixel passes.
//!
//! A 60 MP photograph is 240 MB of RGBA, and every stage of `save::bake`
//! walks all of it. Those walks are *pure per-pixel*: each output byte depends
//! on its own input byte and on nothing its neighbours did, so splitting the
//! buffer into bands and handing each to a thread cannot change a single
//! result — which is the only reason it is allowed here at all (§2.6: a save
//! is deterministic, and its tests are the proof). A pass that carries state
//! across pixels — dithering, error diffusion, the mosaic's per-cell sums —
//! stays sequential.
//!
//! No dependency: `std::thread::scope` borrows the buffer for the length of
//! the split, which is exactly the lifetime `chunks_mut` already hands out.

/// Below this, spawning threads costs more than the work they take away.
const MIN_PIXELS: usize = 1 << 20;

/// More bands than this buys nothing on a memory-bound byte walk, and costs a
/// thread each.
const MAX_BANDS: usize = 8;

/// How many bands a `pixels`-pixel pass should be split into. 1 means "do it
/// on this thread", which is the small-image answer and the single-core one.
fn bands_for(pixels: usize) -> usize {
    if pixels < MIN_PIXELS {
        return 1;
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .clamp(1, MAX_BANDS)
}

/// Run `f` over `data` in parallel bands.
///
/// `unit` is the granularity a band may not be split inside — 4 for a packed
/// RGBA byte buffer, one row's worth of bytes for a pass that needs to know
/// which row it is on. `pixels` is what the size threshold is judged on.
///
/// `f` is given the index of the band's **first unit** and the band itself, so
/// a positional pass can recover its coordinates. Bands are disjoint and are
/// visited in whatever order the threads get to them; the work must therefore
/// depend on nothing but the band it is handed.
pub(crate) fn for_bands<T, F>(data: &mut [T], unit: usize, pixels: usize, f: F)
where
    T: Send,
    F: Fn(usize, &mut [T]) + Sync,
{
    let bands = bands_for(pixels);
    if bands <= 1 || unit == 0 || data.len() <= unit {
        f(0, data);
        return;
    }
    let units = data.len().div_ceil(unit);
    let per = units.div_ceil(bands).max(1);
    std::thread::scope(|scope| {
        for (i, band) in data.chunks_mut(per * unit).enumerate() {
            let f = &f;
            scope.spawn(move || f(i * per, band));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every unit is visited exactly once, with the index it was promised —
    /// whatever the band count, and including the short last band.
    #[test]
    fn the_bands_cover_the_buffer_exactly_once() {
        for len in [0usize, 1, 4, 7, 64, 1000, 4096, 5001] {
            let mut data: Vec<u32> = vec![0; len];
            for_bands(&mut data, 4, usize::MAX, |start, band| {
                for (i, v) in band.iter_mut().enumerate() {
                    *v = (start * 4 + i) as u32 + 1;
                }
            });
            let want: Vec<u32> = (1..=len as u32).collect();
            assert_eq!(data, want, "len {len}");
        }
    }

    /// A small buffer never spawns — and still produces the same answer.
    #[test]
    fn a_small_buffer_stays_on_this_thread() {
        assert_eq!(bands_for(0), 1);
        assert_eq!(bands_for(MIN_PIXELS - 1), 1);
        assert!(bands_for(MIN_PIXELS) >= 1);
    }
}
