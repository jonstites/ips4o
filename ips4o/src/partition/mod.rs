//! One partitioning step, as phases shared by the sequential sort
//! ([`crate::sequential::partition`]) and the parallel sort
//! (`parallel::partition`).
//!
//! A step over `v` has six phases:
//!
//! 1. **Splitters** ([`SplitterGuard::select`]). Sample, sort the sample,
//!    gather the `m = 2^L - 1` splitters in `v[..m]`, and move them into
//!    the classifier. `v[..m]` is now logically uninitialized; the step
//!    partitions `data = v[m..]`.
//! 2. **Local classification** ([`local`]). Stream through `data` (or each
//!    stripe of it, in parallel), putting each element into its bucket's
//!    buffer. Full buffers are written back to the front of `data` (or of
//!    the stripe) as blocks, and their bucket ids are recorded.
//! 3. **Bookkeeping** ([`buckets`]). Bucket boundaries and block-aligned
//!    areas ([`Buckets`]), and each area's full blocks moved to its front
//!    ([`compact_areas`], parallel sort only: in the sequential sort they
//!    already are).
//! 4. **Block permutation** ([`permute`]). Move every full block into the
//!    block-aligned area of its bucket.
//! 5. **Cleanup** ([`cleanup`]). Fix the unaligned edges of each bucket and
//!    empty the buffers into the remaining gaps.
//! 6. **Splitter reinsertion** ([`splitters::Splitters::reinsert`]). Close the
//!    `m` holes at the front, putting each splitter after its bucket.
//!
//! # Coordinates
//!
//! Each phase works in one of four index spaces:
//! - **Bucket ids**: `0..num_buckets`.
//! - **`data` offsets**: element indices in `data = v[m..]` (`Buckets::range`,
//!   `Placed::spill`, `Holes`).
//! - **Block indices**: `data` offsets divided by `block_size`
//!   (`Buckets::area`, `Placed::write`, `block_ids`, `filled`).
//! - **`v` offsets**: final element indices in `v` after splitters go back in
//!   (`Partition::bucket_ranges` / `buckets_to_sort`).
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
//! After phase 2, [`SplitterGuard::commit`] replaces the restore guard with
//! [`splitters::Splitters`], which owns an
//! [`AbortOnUnwind`](crate::util::AbortOnUnwind). Phases 3–6 only copy memory:
//! because bucket ids were recorded in phase 2, they never consult the
//! comparator, and the counting arguments that keep them in bounds hold
//! whatever it returned. If an internal bug panics anyway, `Splitters` aborts
//! the process instead of unwinding past half-moved data.

mod buckets;
pub(crate) mod cleanup;
pub(crate) mod local;
pub(crate) mod permute;
mod scratch;
mod splitters;

use std::ops::Range;

use crate::classifier::BucketLayout;

pub(crate) use buckets::Buckets;
#[cfg(feature = "parallel")]
pub(crate) use buckets::compact_areas;
pub(crate) use scratch::Scratch;
#[cfg(feature = "parallel")]
pub(crate) use scratch::{Buffers, uninit_vec};
pub(crate) use splitters::SplitterGuard;

/// The result of one partitioning step.
pub(crate) struct Partition {
    pub(crate) layout: BucketLayout,
    /// Where the buckets were before the splitters went back in. Bucket `b`
    /// ends up at `buckets.range(b)` shifted by the number of splitters
    /// placed before it.
    pub(crate) buckets: Buckets,
}

impl Partition {
    /// Where each bucket ended up, in order. Splitters sit between buckets,
    /// so bucket `b` is shifted right by the number of splitters before it.
    pub(crate) fn bucket_ranges(&self) -> impl Iterator<Item = Range<usize>> + '_ {
        let mut shift = 0;
        (0..self.layout.num_buckets()).map(move |b| {
            let range = self.buckets.range(b);
            let range = range.start + shift..range.end + shift;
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
