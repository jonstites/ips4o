//! The sequential sort: partitions with [`partition()`] (all six phases of
//! [`crate::partition`] on one thread) and recurses into the buckets.

use std::cmp::Ordering;
use std::mem;

use crate::classifier::select_splitters;
use crate::config::{Config, base_case_size, block_size};
use crate::partition::permute::Placed;
use crate::partition::permute::{BlockPermutation, LocalPointers};
use crate::partition::{Partition, Scratch, SplitterGuard, bucket_starts, local};
use crate::util::{AbortOnUnwind, Rng, base_case_sort, is_less};

/// Sorts `v` in place.
pub(crate) fn sort<T, F, C>(v: &mut [T], compare: &mut F, seed: u64)
where
    F: FnMut(&T, &T) -> Ordering,
    C: Config,
{
    // Matches std: sorting zero-sized values never calls the comparator.
    if mem::size_of::<T>() == 0 || v.len() < 2 {
        return;
    }
    if sort_if_presorted(v, compare) {
        return;
    }
    // See `reference::sort_with_config` for the reasoning.
    let depth_limit = 2 * v.len().ilog2();
    sort_unchecked::<T, F, C>(v, compare, seed, depth_limit);
}

/// The sort after the entry checks (zero-sized types, presorted input):
/// partitions recursively, with at most `depth_limit` levels.
pub(crate) fn sort_unchecked<T, F, C>(v: &mut [T], compare: &mut F, seed: u64, depth_limit: u32)
where
    F: FnMut(&T, &T) -> Ordering,
    C: Config,
{
    let mut scratch = Scratch::new(block_size::<T, C>());
    sort_unchecked_with::<T, F, C>(v, compare, seed, depth_limit, &mut scratch);
}

/// [`sort_unchecked`] with caller-provided scratch space (empty buffers,
/// for `T` and `C`'s block size), which is left empty again on return.
pub(crate) fn sort_unchecked_with<T, F, C>(
    v: &mut [T],
    compare: &mut F,
    seed: u64,
    depth_limit: u32,
    scratch: &mut Scratch<T>,
) where
    F: FnMut(&T, &T) -> Ordering,
    C: Config,
{
    let mut rng = Rng::new(seed);
    recurse::<T, F, C>(v, compare, &mut rng, scratch, depth_limit);
}

/// Handles input that is already sorted, or sorted in reverse, in O(n).
///
/// The first and last elements decide which order to check for, and the
/// scan stops at the first pair out of that order, so unsorted input costs
/// only a few comparisons. A non-increasing input is reversed, which is fine
/// even with equal elements because the sort is unstable. Returns whether
/// `v` is now sorted. Panic-safe: only compares, and reverses with swaps.
pub(crate) fn sort_if_presorted<T, F>(v: &mut [T], compare: &mut F) -> bool
where
    F: FnMut(&T, &T) -> Ordering,
{
    let mut is_less = is_less(compare);
    let n = v.len();
    if is_less(&v[n - 1], &v[0]) {
        if v.windows(2).all(|w| !is_less(&w[0], &w[1])) {
            v.reverse();
            return true;
        }
    } else if v.windows(2).all(|w| !is_less(&w[1], &w[0])) {
        return true;
    }
    false
}

fn recurse<T, F, C>(
    v: &mut [T],
    compare: &mut F,
    rng: &mut Rng,
    scratch: &mut Scratch<T>,
    depth_limit: u32,
) where
    F: FnMut(&T, &T) -> Ordering,
    C: Config,
{
    if v.len() <= base_case_size::<T, C>() || depth_limit == 0 {
        base_case_sort(v, compare);
        return;
    }
    let part = partition::<T, F, C>(v, compare, rng, scratch);
    for range in part.buckets_to_sort() {
        recurse::<T, F, C>(&mut v[range], compare, rng, scratch, depth_limit - 1);
    }
}

/// Partitions `v` into buckets with splitters in between. Requires
/// `v.len() > base_case_size::<T, C>()`.
pub(crate) fn partition<T, F, C>(
    v: &mut [T],
    compare: &mut F,
    rng: &mut Rng,
    scratch: &mut Scratch<T>,
) -> Partition
where
    F: FnMut(&T, &T) -> Ordering,
    C: Config,
{
    // Phase 1: choose splitters (only swaps, so panics are harmless).
    let layout = select_splitters::<T, F, C>(v, compare, rng);
    let m = layout.num_splitters();
    let n = v.len();
    // From here on, all access goes through `base`, until we return.
    let base = v.as_mut_ptr();
    // SAFETY: `select_splitters` put the sorted splitters in `v[..m]`, and
    // nothing touches `v[..m]` until the guard is consumed or dropped.
    let splitters = unsafe { SplitterGuard::take(base, layout) };

    // Phase 2: local classification (calls the comparator; has its own guard).
    // SAFETY: `m <= n`, so `data[..len]` is the initialized rest of `v`.
    let data = unsafe { base.add(m) };
    let len = n - m;
    scratch.prepare(layout.num_buckets(), len);
    // SAFETY: as above; `scratch` was just prepared and its buffers are empty.
    let written = unsafe { local::classify(data, len, splitters.classifier(), compare, scratch) };

    // Phases 3-6 never call the comparator and must not unwind.
    let bomb = AbortOnUnwind;

    // Phase 3: bookkeeping. Full blocks fill `data[..written]`, so each area
    // already holds its full blocks at the front.
    let bucket_starts = bucket_starts(&scratch.bucket_sizes, len);
    let bs = scratch.block_size;
    let filled: Vec<usize> = (0..layout.num_buckets())
        .map(|b| {
            (written / bs).clamp(
                bucket_starts[b].div_ceil(bs),
                bucket_starts[b + 1].div_ceil(bs),
            )
        })
        .collect();

    // Phase 4: block permutation.
    let overflow = scratch.overflow_ptr();
    // SAFETY: `local::classify` left full blocks in `data[..written]`, with
    // ids in `scratch.block_ids`, and the rest of `data[..len]` empty. Each
    // bucket's blocks fit in its area (see `local::classify`).
    let permutation = unsafe {
        BlockPermutation::<_, LocalPointers>::new(
            data,
            len,
            bs,
            &bucket_starts,
            &filled,
            &scratch.block_ids,
            overflow,
        )
    };
    permutation.run(0, &mut scratch.swap);
    let placed = permutation.finish();

    // Phase 5: cleanup.
    // SAFETY: the state block permutation leaves, with `scratch`'s buffers.
    unsafe { cleanup(data, &placed, scratch) };

    // Phase 6: splitters back between the buckets.
    // SAFETY: `data` is fully partitioned, with bucket sizes from
    // `bucket_starts`.
    unsafe { splitters.reinsert(&bucket_starts) };
    bomb.defuse();

    Partition {
        layout,
        bucket_starts,
    }
}

/// Phase 5, cleanup, for the sequential sort: fills the buckets in order,
/// so each bucket's head was emptied by the previous bucket, which moved its
/// spill out. The spill can then be moved straight from where it is.
///
/// # Safety
///
/// The state that block permutation returns (`placed`), for `data` and
/// `scratch`'s overflow block, with `scratch`'s buffers holding the rest.
unsafe fn cleanup<T>(data: *mut T, placed: &Placed<'_>, scratch: &mut Scratch<T>) {
    let bs = scratch.block_size;
    let buffers = scratch.buffers_ptr();
    let overflow = scratch.overflow_ptr();
    for b in 0..placed.write.len() {
        // Pointer arithmetic only: an empty spill may lie past the end.
        let spill = data.wrapping_add(placed.spill(b).start);
        let fill = mem::take(&mut scratch.buffer_fill[b]);
        // SAFETY: buckets before `b` are done, so `b`'s head is empty; its
        // spill (in later buckets' ranges) and its buffer (with `fill`
        // elements) hold its remaining elements.
        unsafe {
            placed.fill_bucket(
                data,
                b,
                spill,
                overflow,
                [(buffers.add(b * bs).cast_const(), fill)],
            )
        };
    }
}
