//! Phase 3: bookkeeping. Where each bucket goes ([`Buckets`]), and each
//! bucket's area with its full blocks moved to the front (`compact_areas`).

use std::ops::Range;
#[cfg(feature = "parallel")]
use std::ptr;

/// The final ranges of one step's buckets within the partitioned data
/// (before the splitters go back in), and their block-aligned *areas*.
///
/// Bucket `b` covers `[start, end) = range(b)`. Its area is the blocks that
/// begin inside that range, from `ceil(start / B)` to `ceil(end / B)` (`B`
/// the block size). An area holds at least `floor(size / B)` blocks, which
/// is at least the bucket's block count (see `local::classify`), so block
/// permutation never runs out of room. The last area's final block can extend
/// past the end of `data`, when `data`'s length is not a multiple of `B`.
pub(crate) struct Buckets {
    /// `num_buckets + 1` prefix sums of the bucket sizes.
    starts: Vec<usize>,
    block_size: usize,
}

impl Buckets {
    /// From the bucket sizes, which must add up to `len`.
    pub(crate) fn from_sizes(sizes: &[usize], len: usize, block_size: usize) -> Self {
        let mut starts = Vec::with_capacity(sizes.len() + 1);
        let mut total = 0;
        starts.push(0);
        for &size in sizes {
            total += size;
            starts.push(total);
        }
        assert_eq!(total, len, "bucket sizes don't add up");
        Buckets { starts, block_size }
    }

    #[inline]
    pub(crate) fn num_buckets(&self) -> usize {
        self.starts.len() - 1
    }

    /// Elements in all buckets together.
    #[inline]
    pub(crate) fn total_len(&self) -> usize {
        self.starts[self.num_buckets()]
    }

    #[inline]
    pub(crate) fn block_size(&self) -> usize {
        self.block_size
    }

    /// Bucket `b`'s elements, as positions in the partitioned data.
    #[inline]
    pub(crate) fn range(&self, b: usize) -> Range<usize> {
        self.starts[b]..self.starts[b + 1]
    }

    /// Bucket `b`'s area, as block indices.
    #[inline]
    pub(crate) fn area(&self, b: usize) -> Range<usize> {
        self.starts[b].div_ceil(self.block_size)..self.starts[b + 1].div_ceil(self.block_size)
    }
}

/// Within each bucket's area, moves the full blocks to the front, so that
/// each area is `[full blocks | empty]` as block permutation expects.
/// Returns, for each bucket, the end of its full blocks (a block index).
///
/// `full(block)` says whether a block position holds a full block. Only the
/// parallel sort needs this: each stripe has its own run of full blocks, so
/// an area spanning a stripe boundary has a gap in the middle. The
/// sequential sort's full blocks are one run at the front of the data, so
/// its areas are already compact (calling this anyway cost about 1% for
/// small blocks).
///
/// # Safety
///
/// `data[..buckets.total_len()]` must be valid for reads and writes, hold a
/// full block wherever `full` says so, with its bucket in `ids` (by block
/// position), and be uninitialized everywhere else.
#[cfg(feature = "parallel")]
pub(crate) unsafe fn compact_areas<T>(
    data: *mut T,
    buckets: &Buckets,
    ids: &mut [u16],
    full: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let bs = buckets.block_size();
    let blocks = buckets.total_len() / bs;
    (0..buckets.num_buckets())
        .map(|b| {
            let area = buckets.area(b);
            let mut write = area.start;
            for block in area.start..area.end.min(blocks) {
                if full(block) {
                    if block != write {
                        // SAFETY: `block` is full, `write < block` is empty
                        // (everything full before `block` is already packed
                        // below `write`); both are whole blocks in `data`.
                        unsafe {
                            ptr::copy_nonoverlapping(data.add(block * bs), data.add(write * bs), bs)
                        };
                        ids[write] = ids[block];
                    }
                    write += 1;
                }
            }
            write
        })
        .collect()
}
