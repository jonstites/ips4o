//! One partitioning step, as phases shared by the sequential sort
//! ([`crate::sequential::partition`]) and the parallel sort
//! (`parallel::partition`).
//!
//! A step over `v` has six phases:
//!
//! 1. **Splitters** ([`crate::classifier::select_splitters`],
//!    [`SplitterGuard::take`]). Sample, sort the sample, gather the
//!    `m = 2^L - 1` splitters in `v[..m]`, and move them into the
//!    classifier. `v[..m]` is now logically uninitialized; the step
//!    partitions `data = v[m..]`.
//! 2. **Local classification** ([`local`]). Stream through `data` (or each
//!    stripe of it, in parallel), putting each element into its bucket's
//!    buffer. Full buffers are written back to the front of `data` (or of
//!    the stripe) as blocks, and their bucket ids are recorded.
//! 3. **Bookkeeping**. Bucket boundaries ([`bucket_starts`]), and where
//!    each bucket's full blocks end within its area. In the parallel sort,
//!    this also moves full blocks over the gaps between stripes.
//! 4. **Block permutation** ([`permute`]). Move every full block into the
//!    block-aligned area of its bucket.
//! 5. **Cleanup** ([`cleanup`]). Fix the unaligned edges of each bucket and
//!    empty the buffers into the remaining gaps.
//! 6. **Splitter reinsertion** ([`SplitterGuard::reinsert`]). Close the `m`
//!    holes at the front, putting each splitter after its bucket.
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
//! Phases 3–6 only copy memory. Because bucket ids were recorded in phase 2,
//! they never consult the comparator, and the counting arguments that keep
//! them in bounds hold whatever it returned. They run under
//! [`AbortOnUnwind`](crate::util::AbortOnUnwind), so an internal bug aborts
//! the process instead of unwinding past half-moved data.

pub(crate) mod cleanup;
pub(crate) mod local;
pub(crate) mod permute;
mod scratch;
mod splitters;

use std::ops::Range;

use crate::classifier::BucketLayout;

pub(crate) use scratch::{Scratch, uninit_vec};
pub(crate) use splitters::SplitterGuard;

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
