//! The in-place sequential sort.
//!
//! One partitioning step ([`partition`]) has five phases:
//!
//! 1. **Splitters.** Sample, sort the sample, gather the `m = 2^L - 1`
//!    splitters in `v[..m]`, and move them into the classifier. `v[..m]` is
//!    now logically uninitialized; the step partitions `data = v[m..]`.
//! 2. **Local classification** ([`local`]). Stream through `data`, putting
//!    each element into its bucket's buffer. Full buffers are written back to
//!    the front of `data` as blocks, and their bucket ids are recorded.
//! 3. **Block permutation** ([`permute`]). Move every full block into the
//!    block-aligned area of its bucket.
//! 4. **Cleanup** ([`cleanup`]). Fix the unaligned edges of each bucket and
//!    empty the buffers into the remaining gaps.
//! 5. **Splitter reinsertion** ([`cleanup::reinsert_splitters`]). Close the
//!    `m` holes at the front, putting each splitter after its bucket.
//!
//! # Safety model
//!
//! Every element exists exactly once at all times: in the slice, a bucket
//! buffer, a swap or overflow block, or the classifier. Only phases 1 and 2
//! call the comparator:
//!
//! - Phase 1 only swaps elements, so the slice stays a permutation.
//! - In phase 2, guards restore the slice if the comparator panics: buffer
//!   contents go back into the holes, and the splitters back to `v[..m]`.
//!
//! Phases 3–5 only copy memory. Because bucket ids were recorded in phase 2,
//! they never consult the comparator, and the counting arguments that keep
//! them in bounds hold whatever it returned. They run under
//! [`AbortOnUnwind`], so an internal bug aborts the process instead of
//! unwinding past half-moved data.

pub(crate) mod cleanup;
pub(crate) mod local;
pub(crate) mod permute;
mod scratch;

use std::cmp::Ordering;
use std::mem::{self, ManuallyDrop};
use std::ops::Range;
use std::ptr;

use permute::{BlockPermutation, LocalPointers};

use crate::classifier::{BucketLayout, Classifier, select_splitters};
use crate::config::{Config, base_case_size, block_size};
use crate::util::{AbortOnUnwind, Rng, base_case_sort, is_less};

pub(crate) use scratch::{Scratch, uninit_vec};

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

/// The result of one partitioning step.
pub(crate) struct Partition {
    pub(crate) layout: BucketLayout,
    /// Prefix sums of the bucket sizes (`num_buckets + 1` entries). Bucket
    /// `b` ends up at `bucket_starts[b]` plus the number of splitters placed
    /// before it.
    pub(crate) bucket_starts: Vec<usize>,
}

impl Partition {
    /// Where each bucket ended up, in order. Splitters sit between buckets,
    /// so bucket `b` is shifted right by the number of splitters before it.
    pub(crate) fn bucket_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let mut shift = 0;
        (0..self.layout.num_buckets()).map(move |b| {
            let range = self.bucket_starts[b] + shift..self.bucket_starts[b + 1] + shift;
            if self.layout.splitter_after(b).is_some() {
                shift += 1;
            }
            range
        })
    }

    /// The ranges of the buckets that still need sorting, in order: every
    /// bucket with more than one element, except equality buckets.
    pub(crate) fn buckets_to_sort(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        self.bucket_ranges()
            .enumerate()
            .filter(|(b, range)| !self.layout.is_equality_bucket(*b) && range.len() > 1)
            .map(|(_, range)| range)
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

    // Phases 3-5 never call the comparator and must not unwind.
    let bomb = AbortOnUnwind;
    let bucket_starts = bucket_starts(&scratch.bucket_sizes, len);

    // Full blocks fill `data[..written]`, so each area holds its full blocks
    // at the front.
    let bs = scratch.block_size;
    let filled: Vec<usize> = (0..layout.num_buckets())
        .map(|b| {
            (written / bs).clamp(
                bucket_starts[b].div_ceil(bs),
                bucket_starts[b + 1].div_ceil(bs),
            )
        })
        .collect();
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
    // SAFETY: the state block permutation leaves, with `scratch`'s buffers.
    unsafe { cleanup::cleanup(data, &placed, scratch) };
    // SAFETY: `data` is fully partitioned, with bucket sizes from
    // `bucket_starts`.
    unsafe { splitters.reinsert(&bucket_starts) };
    bomb.defuse();

    Partition {
        layout,
        bucket_starts,
    }
}

/// Prefix sums of the bucket sizes, which must add up to `len`: bucket `b`
/// covers `[starts[b], starts[b + 1])` of the partitioned data (before the
/// splitters go back in).
pub(crate) fn bucket_starts(sizes: &[usize], len: usize) -> Vec<usize> {
    let mut starts = Vec::with_capacity(sizes.len() + 1);
    let mut total = 0;
    starts.push(0);
    for &size in sizes {
        total += size;
        starts.push(total);
    }
    assert_eq!(total, len, "bucket sizes don't add up");
    starts
}

/// Owns the splitters while they are out of the slice: phases 1 to 5 of a
/// partitioning step. If dropped (that is, if the comparator panics during
/// local classification), it writes them back into the slots they came
/// from; on success, [`SplitterGuard::reinsert`] puts them between the
/// buckets instead.
pub(crate) struct SplitterGuard<T> {
    classifier: ManuallyDrop<Classifier<T>>,
    /// The `m` uninitialized slots at the front of the slice.
    slots: *mut T,
}

impl<T> SplitterGuard<T> {
    /// Moves the `m = layout.num_splitters()` splitters out of `base[..m]`
    /// into a classifier. `base[..m]` is uninitialized until the guard is
    /// consumed or dropped.
    ///
    /// # Safety
    ///
    /// `base[..m]` must hold the splitters in sorted order, be valid for
    /// reads and writes, and not be accessed by anything else until the
    /// guard is consumed or dropped.
    pub(crate) unsafe fn take(base: *mut T, layout: BucketLayout) -> Self {
        let m = layout.num_splitters();
        let mut sorted = Vec::with_capacity(m);
        // Nothing here calls user code; the bomb turns an internal panic
        // into an abort while the splitters exist only in `sorted`.
        let bomb = AbortOnUnwind;
        // SAFETY: `base[..m]` holds `m` initialized elements, and `sorted`
        // has room for `m`. Ownership moves to `sorted`; `base[..m]` counts
        // as uninitialized from here on.
        unsafe {
            ptr::copy_nonoverlapping(base, sorted.as_mut_ptr(), m);
            sorted.set_len(m);
        }
        let guard = SplitterGuard {
            classifier: ManuallyDrop::new(Classifier::new(sorted, layout.has_equal_buckets())),
            slots: base,
        };
        bomb.defuse();
        guard
    }

    pub(crate) fn classifier(&self) -> &Classifier<T> {
        &self.classifier
    }

    /// Disarms the guard and puts the splitters back, each right after the
    /// bucket [`BucketLayout::splitter_after`] names.
    ///
    /// # Safety
    ///
    /// The `m` slots must be followed by the fully partitioned data, with
    /// bucket sizes from `bucket_starts`.
    pub(crate) unsafe fn reinsert(self, bucket_starts: &[usize]) {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is never dropped, so the classifier is taken once.
        let classifier = unsafe { ManuallyDrop::take(&mut this.classifier) };
        let layout = classifier.layout();
        // SAFETY: per the contract, and the slots are the splitters' hole.
        unsafe {
            cleanup::reinsert_splitters(
                this.slots,
                layout.num_splitters(),
                bucket_starts,
                classifier.into_sorted_splitters(),
                layout,
            )
        };
    }
}

impl<T> Drop for SplitterGuard<T> {
    fn drop(&mut self) {
        // SAFETY: drop runs once, and `reinsert` forgets `self`, so this is
        // the only take.
        let classifier = unsafe { ManuallyDrop::take(&mut self.classifier) };
        for (i, splitter) in classifier.into_sorted_splitters().into_iter().enumerate() {
            // SAFETY: `slots` has room for exactly the `m` splitters, and
            // those slots are uninitialized.
            unsafe { self.slots.add(i).write(splitter) };
        }
    }
}
