//! Phase 5: cleanup, the parts shared by the sequential and parallel sorts.
//!
//! Cleanup completes each bucket `[start, end)`. After block permutation, a
//! bucket looks like this (`|` marks block boundaries, `B` the block size):
//!
//! ```text
//!        start  area                       blocks_end  end
//!   ... ---|-----|-----------------------------|--------|------ ...
//!          [head)[ full blocks of this bucket )[ tail  )
//! ```
//!
//! - The **head** `[start, area)` lies in the previous area, which may have
//!   *spilled* its last block into it.
//! - The **spill** is the part of this bucket's last block past `end` (when
//!   `blocks_end > end`). It is shorter than the head: the bucket has at most
//!   `size / B` blocks, so `blocks_end - area <= size`, that is,
//!   `blocks_end - end <= area - start`.
//! - The **tail** `[blocks_end, end)` is empty (when `blocks_end < end`).
//!   A bucket has either a tail or a spill, never both; a tiny bucket wholly
//!   inside one block has `end < area` (so `blocks_end == area > end`), making
//!   the head cover the whole bucket and both the tail and spill empty.
//!
//! The head and tail are filled from the spill, the overflow block (if this
//! bucket owns it), and the bucket's buffers ([`Placed::fill_bucket`]).
//! These add up exactly, because they are this bucket's elements that are
//! not yet in its range.
//!
//! A bucket's head must be empty before it is filled, that is, the previous
//! bucket's spill must have moved out. The sequential sort
//! (`sequential::cleanup`) handles buckets in order; the parallel sort
//! (`parallel::cleanup`) first moves every spill out of the way.

use std::ops::Range;
use std::ptr;

use super::permute::Placed;

impl Placed<'_> {
    /// Where bucket `b`'s area starts, and where its placed blocks
    /// physically end (the overflow block, if any, lives elsewhere).
    #[inline]
    fn area_and_blocks_end(&self, b: usize) -> (usize, usize) {
        let bs = self.buckets.block_size();
        let area = self.buckets.area(b).start * bs;
        let overflow = if self.overflow_bucket == Some(b) {
            bs
        } else {
            0
        };
        (area, self.write[b] * bs - overflow)
    }

    /// Where bucket `b`'s spill is (possibly empty). It never overlaps
    /// another bucket's spill, nor bucket `b`'s holes.
    #[inline]
    pub(crate) fn spill(&self, b: usize) -> Range<usize> {
        let (area, blocks_end) = self.area_and_blocks_end(b);
        let from = self.buckets.range(b).end.max(area);
        from..blocks_end.max(from)
    }

    /// Fills bucket `b`'s head and tail, moving its spill from `spill` (as
    /// many elements as [`Placed::spill`] says), then the overflow block if
    /// `b` owns it, then each `(buffer, count)` in `buffers`.
    ///
    /// # Safety
    ///
    /// `data` and `overflow` must be in the state the block permutation
    /// that returned `self` left them in, and bucket `b`'s head must be
    /// empty. `spill` and `buffers` must hold bucket `b`'s remaining
    /// elements, outside its holes, and are moved from. `spill` is ignored
    /// (and need not be valid to dereference) when `self.spill(b).is_empty()`,
    /// and `overflow` is ignored when `self.overflow_bucket != Some(b)`.
    pub(crate) unsafe fn fill_bucket<T>(
        &self,
        data: *mut T,
        b: usize,
        spill: *const T,
        overflow: *const T,
        buffers: impl IntoIterator<Item = (*const T, usize)>,
    ) {
        let Range { start, end } = self.buckets.range(b);
        let (area, blocks_end) = self.area_and_blocks_end(b);
        let head = start..area.min(end);
        let tail = blocks_end.min(end).max(head.end)..end;
        let mut holes = Holes {
            data,
            ranges: [head, tail],
        };
        // SAFETY: (all fills) per the contract, each source holds this
        // bucket's elements, outside the holes, which are its empty slots.
        unsafe {
            holes.fill(spill, self.spill(b).len());
            if self.overflow_bucket == Some(b) {
                holes.fill(overflow, self.buckets.block_size());
            }
            for (buffer, count) in buffers {
                holes.fill(buffer, count);
            }
        }
        assert!(holes.is_full(), "bucket {b} has unfilled holes");
    }
}

/// Up to two runs of uninitialized slots in `data`, filled in order.
struct Holes<T> {
    data: *mut T,
    ranges: [Range<usize>; 2],
}

impl<T> Holes<T> {
    /// Moves `count` elements from `src` into the next holes.
    ///
    /// # Safety
    ///
    /// `src[..count]` must be initialized, must not overlap the holes, and is
    /// moved from (`src` is not used if `count` is 0). The holes must be
    /// uninitialized slots of `data`.
    unsafe fn fill(&mut self, mut src: *const T, mut count: usize) {
        if count == 0 {
            return;
        }
        for range in &mut self.ranges {
            let n = count.min(range.len());
            // SAFETY: per the contract, `n` initialized source elements move
            // into `n` uninitialized, non-overlapping slots.
            unsafe { ptr::copy_nonoverlapping(src, self.data.add(range.start), n) };
            range.start += n;
            // SAFETY: `n <= count`, so this stays within the source.
            src = unsafe { src.add(n) };
            count -= n;
        }
        assert_eq!(count, 0, "more elements than holes");
    }

    fn is_full(&self) -> bool {
        self.ranges.iter().all(Range::is_empty)
    }
}
