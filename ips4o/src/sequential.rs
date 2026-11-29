//! The sequential sort: partitions with [`partition()`] (all six phases of
//! [`crate::partition`] on one thread) and recurses into the buckets.

use std::cmp::Ordering;
use std::marker::PhantomData;
use std::mem;

use crate::config::{Config, base_case_size, block_size, depth_limit};
use crate::partition::permute::Placed;
use crate::partition::permute::{BlockPermutation, LocalPointers};
use crate::partition::{Buckets, Partition, Scratch, SplitterGuard, local};
use crate::util::{Rng, base_case_sort, is_less};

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
    let mut scratch = Scratch::new(block_size::<T, C>());
    Sorter::<T, F, C>::new(compare, seed, &mut scratch).sort(v, depth_limit(v.len()));
}

/// The state that every level of one sequential sort shares.
pub(crate) struct Sorter<'a, T, F, C> {
    compare: &'a mut F,
    rng: Rng,
    /// Empty buffers between partitioning steps.
    scratch: &'a mut Scratch<T>,
    config: PhantomData<fn() -> C>,
}

impl<'a, T, F, C> Sorter<'a, T, F, C>
where
    F: FnMut(&T, &T) -> Ordering,
    C: Config,
{
    /// `scratch` must have empty buffers, for `T` and `C`'s block size; it
    /// is left empty again after each sort.
    pub(crate) fn new(compare: &'a mut F, seed: u64, scratch: &'a mut Scratch<T>) -> Self {
        Sorter {
            compare,
            rng: Rng::new(seed),
            scratch,
            config: PhantomData,
        }
    }

    /// Sorts `v`, partitioning recursively with at most `depth_limit`
    /// levels. Skips the entry checks (zero-sized types, presorted input).
    pub(crate) fn sort(&mut self, v: &mut [T], depth_limit: u32) {
        if v.len() <= base_case_size::<T, C>() || depth_limit == 0 {
            base_case_sort(v, self.compare);
            return;
        }
        let part = partition::<T, F, C>(v, self.compare, &mut self.rng, self.scratch);
        for range in part.buckets_to_sort() {
            self.sort(&mut v[range], depth_limit - 1);
        }
    }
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
    // Phase 1: splitters (only swaps, so panics are harmless). From here on,
    // `v` is only reachable through `splitters` and `data[..len]`.
    let (splitters, data, len) = SplitterGuard::select::<F, C>(v, compare, rng);
    let layout = splitters.classifier().layout();

    // Phase 2: local classification (calls the comparator; has its own guard).
    scratch.prepare(layout.num_buckets(), len);
    // SAFETY: `data[..len]` is the initialized rest of `v`, only reachable
    // here; `scratch` was just prepared and its buffers are empty.
    let written = unsafe { local::classify(data, len, splitters.classifier(), compare, scratch) };

    // Phases 3-6 never call the comparator; any unwind from here aborts.
    let splitters = splitters.commit();

    // Phase 3: bookkeeping. Full blocks fill `data[..written]`, so each
    // area's full blocks (those before `full_blocks`) are already at its
    // front, and only their end needs finding.
    let buckets = Buckets::from_sizes(&scratch.bucket_sizes, len, scratch.block_size);
    let full_blocks = written / scratch.block_size;
    let filled: Vec<usize> = (0..buckets.num_buckets())
        .map(|b| {
            let area = buckets.area(b);
            full_blocks.clamp(area.start, area.end)
        })
        .collect();

    // Phase 4: block permutation.
    let overflow = scratch.overflow_ptr();
    // SAFETY: areas hold their full blocks at the front (`filled`), with
    // ids in `scratch.block_ids`, and the rest of `data[..len]` is empty.
    // Each bucket's blocks fit in its area (see `local::classify`).
    let permutation = unsafe {
        BlockPermutation::<_, LocalPointers>::new(
            data,
            &buckets,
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

    // Phase 6: splitters back between the buckets (also disarms abort).
    // SAFETY: `data` is fully partitioned, laid out as `buckets` says.
    unsafe { splitters.reinsert(&buckets) };

    Partition { layout, buckets }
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
    let overflow = scratch.overflow_ptr();
    let mut buffers = scratch.buffers();
    for b in 0..placed.buckets.num_buckets() {
        // Pointer arithmetic only: an empty spill may lie past the end.
        let spill = data.wrapping_add(placed.spill(b).start);
        let buffer = buffers.take(b);
        // SAFETY: buckets before `b` are done, so `b`'s head is empty; its
        // spill (in later buckets' ranges) and its buffer hold its
        // remaining elements.
        unsafe { placed.fill_bucket(data, b, spill, overflow, [buffer]) };
    }
}
