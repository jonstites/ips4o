//! Phases 4 and 5 (5 and 6 of the parallel sort): cleanup and splitter
//! reinsertion.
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
//! - The **spill** is the part of this bucket's last block past `end`. It
//!   is shorter than the head: the bucket has at most `size / B` blocks, so
//!   `blocks_end - area <= size`, that is, `blocks_end - end <= area - start`.
//! - The **tail** `[blocks_end, end)` is empty.
//!
//! The head and tail are filled from the spill, the overflow block (if this
//! bucket owns it), and the bucket's buffers ([`Placed::fill_bucket`]).
//! These add up exactly, because they are this bucket's elements that are
//! not yet in its range.
//!
//! A bucket's head must be empty before it is filled, that is, the previous
//! bucket's spill must have moved out. The sequential sort ([`cleanup`])
//! handles buckets in order; the parallel sort first moves every spill out
//! of the way.

use std::mem;
use std::ops::Range;
use std::ptr;

use super::Scratch;
use super::permute::Placed;
use crate::classifier::BucketLayout;

impl Placed<'_> {
    /// Where bucket `b`'s area starts, and where its placed blocks
    /// physically end (the overflow block, if any, lives elsewhere).
    fn area_and_blocks_end(&self, b: usize) -> (usize, usize) {
        let bs = self.block_size;
        let area = self.bucket_starts[b].div_ceil(bs) * bs;
        let overflow = if self.overflow_bucket == Some(b) {
            bs
        } else {
            0
        };
        (area, self.write[b] * bs - overflow)
    }

    /// Where bucket `b`'s spill is (possibly empty). It never overlaps
    /// another bucket's spill, nor bucket `b`'s holes.
    pub(crate) fn spill(&self, b: usize) -> Range<usize> {
        let (area, blocks_end) = self.area_and_blocks_end(b);
        let from = self.bucket_starts[b + 1].max(area);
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
    /// elements, outside its holes, and are moved from.
    pub(crate) unsafe fn fill_bucket<T>(
        &self,
        data: *mut T,
        b: usize,
        spill: *const T,
        overflow: *const T,
        buffers: impl IntoIterator<Item = (*const T, usize)>,
    ) {
        let (start, end) = (self.bucket_starts[b], self.bucket_starts[b + 1]);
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
                holes.fill(overflow, self.block_size);
            }
            for (buffer, count) in buffers {
                holes.fill(buffer, count);
            }
        }
        assert!(holes.is_full(), "bucket {b} has unfilled holes");
    }
}

/// Cleanup for the sequential sort: fills the buckets in order, so each
/// bucket's head was emptied by the previous bucket, which moved its spill
/// out. The spill can then be moved straight from where it is.
///
/// # Safety
///
/// The state that block permutation returns (`placed`), for `data` and
/// `scratch`'s overflow block, with `scratch`'s buffers holding the rest.
pub(super) unsafe fn cleanup<T>(data: *mut T, placed: &Placed<'_>, scratch: &mut Scratch<T>) {
    let bs = scratch.block_size;
    let buffers = scratch.buffers_ptr();
    let overflow = scratch.overflow_ptr();
    for (b, fill) in scratch.buffer_fill[..placed.write.len()]
        .iter_mut()
        .enumerate()
    {
        // Pointer arithmetic only: an empty spill may lie past the end.
        let spill = data.wrapping_add(placed.spill(b).start);
        let fill = mem::take(fill);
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

/// Closes the `num_splitters` holes at the front of the slice, putting
/// splitter `r` after the bucket `layout.splitter_after` names.
///
/// Before:  `[ holes | bucket 0 | bucket 1 | ... ]`
/// After:   `[ bucket 0 | s_1 | bucket 1 | s_2 | ... ]`
///
/// Order within a bucket doesn't matter, so shifting a bucket left by `h`
/// slots only takes moving its last `min(size, h)` elements into the holes
/// in front of it. In total that is at most `m^2 / 2` element moves.
///
/// # Safety
///
/// `base[..num_splitters]` must be uninitialized, followed by the
/// partitioned data with bucket sizes from `bucket_starts`. `splitters` must
/// be the `num_splitters` splitters in sorted order.
pub(crate) unsafe fn reinsert_splitters<T>(
    base: *mut T,
    num_splitters: usize,
    bucket_starts: &[usize],
    splitters: Vec<T>,
    layout: BucketLayout,
) {
    assert_eq!(splitters.len(), num_splitters);
    let mut splitters = splitters.into_iter();
    // Holes occupy `[hole, hole + holes)`, directly before the next bucket.
    let mut hole = 0;
    let mut holes = num_splitters;

    for bucket in 0..layout.num_buckets() {
        let size = bucket_starts[bucket + 1] - bucket_starts[bucket];
        let moved = size.min(holes);
        // SAFETY: the bucket occupies `[hole + holes, hole + holes + size)`.
        // Its last `moved` elements go to `[hole, hole + moved)`, which are
        // holes. The ranges don't overlap because `2 * moved <= holes + size`.
        unsafe {
            ptr::copy_nonoverlapping(base.add(hole + holes + size - moved), base.add(hole), moved);
        }
        // The bucket now occupies `[hole, hole + size)`, the holes follow it.
        hole += size;
        if layout.splitter_after(bucket).is_some() {
            assert!(holes > 0, "more splitter slots than splitters");
            let splitter = splitters.next().expect("one splitter per slot");
            // SAFETY: `hole` is the first of the `holes > 0` holes.
            unsafe { base.add(hole).write(splitter) };
            hole += 1;
            holes -= 1;
        }
    }
    assert!(holes == 0 && splitters.len() == 0, "splitters left over");
}
