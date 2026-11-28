//! Working memory for partitioning steps, allocated once per sort call (once
//! per stripe in the parallel sort) and reused by every step.

use std::mem::{self, MaybeUninit};
use std::ptr;

pub(crate) struct Scratch<T> {
    /// Elements per block.
    pub(crate) block_size: usize,
    /// One block-sized buffer per bucket, back to back.
    buffers: Vec<MaybeUninit<T>>,
    /// Number of elements currently in each bucket's buffer.
    pub(crate) buffer_fill: Vec<usize>,
    /// Total elements classified into each bucket.
    pub(crate) bucket_sizes: Vec<usize>,
    /// Bucket of each full block written back during local classification,
    /// indexed by block position. Recording ids means the later phases never
    /// re-classify, so they never call the comparator.
    pub(crate) block_ids: Vec<u16>,
    /// Two blocks for swapping during block permutation.
    pub(crate) swap: Vec<MaybeUninit<T>>,
    /// Holds the one block that may not fit at the end of the input.
    overflow: Vec<MaybeUninit<T>>,
}

impl<T> Scratch<T> {
    pub(crate) fn new(block_size: usize) -> Self {
        Scratch {
            block_size,
            buffers: Vec::new(),
            buffer_fill: Vec::new(),
            bucket_sizes: Vec::new(),
            block_ids: Vec::new(),
            swap: uninit_vec(2 * block_size),
            overflow: uninit_vec(block_size),
        }
    }

    /// Sizes everything for a step with `num_buckets` buckets over `len`
    /// elements. All buffers must be empty.
    pub(crate) fn prepare(&mut self, num_buckets: usize, len: usize) {
        debug_assert!(
            self.buffer_fill.iter().all(|&fill| fill == 0),
            "buffers not empty"
        );
        let need = num_buckets * self.block_size;
        if self.buffers.len() < need {
            self.buffers.resize_with(need, MaybeUninit::uninit);
        }
        self.buffer_fill.clear();
        self.buffer_fill.resize(num_buckets, 0);
        self.bucket_sizes.clear();
        self.bucket_sizes.resize(num_buckets, 0);
        self.block_ids.clear();
        self.block_ids.resize(len / self.block_size, 0);
    }

    /// The bucket buffers, sized by the last [`Scratch::prepare`].
    pub(crate) fn buffers(&mut self) -> Buffers<'_, T> {
        self.buffers_and_block_ids().0
    }

    /// [`Scratch::buffers`], and the block ids alongside.
    pub(crate) fn buffers_and_block_ids(&mut self) -> (Buffers<'_, T>, &mut [u16]) {
        let buffers = Buffers {
            ptr: self.buffers.as_mut_ptr().cast(),
            block_size: self.block_size,
            fill: &mut self.buffer_fill,
        };
        (buffers, &mut self.block_ids)
    }

    pub(crate) fn overflow_ptr(&mut self) -> *mut T {
        self.overflow.as_mut_ptr().cast()
    }
}

pub(crate) fn uninit_vec<T>(len: usize) -> Vec<MaybeUninit<T>> {
    let mut v = Vec::with_capacity(len);
    v.resize_with(len, MaybeUninit::uninit);
    v
}

/// A view of the bucket buffers: one block-sized buffer per bucket, bucket
/// `b`'s holding `fill[b]` elements.
pub(crate) struct Buffers<'a, T> {
    ptr: *mut T,
    block_size: usize,
    pub(crate) fill: &'a mut [usize],
}

// SAFETY: `&Buffers` has no interior mutability and only hands out raw
// pointers + counts; moving `T`s out through those pointers requires `unsafe`
// and disjoint bucket indices across threads (hence `T: Send`).
#[cfg(feature = "parallel")]
unsafe impl<T: Send> Sync for Buffers<'_, T> {}

impl<T> Buffers<'_, T> {
    /// Elements per buffer (and per block).
    #[inline(always)]
    pub(crate) fn block_size(&self) -> usize {
        self.block_size
    }

    /// Start of bucket `b`'s buffer.
    ///
    /// # Panics
    ///
    /// If there is no bucket `b`.
    #[inline(always)]
    pub(crate) fn buffer(&self, b: usize) -> *mut T {
        assert!(b < self.fill.len(), "no bucket {b}");
        // SAFETY: there is one buffer per bucket, back to back.
        unsafe { self.ptr.add(b * self.block_size) }
    }

    /// Bucket `b`'s buffer and how many elements it holds, without clearing
    /// `fill[b]`. Used by parallel cleanup, where threads read disjoint
    /// buckets from every stripe before [`Buffers::mark_empty`] clears them.
    #[cfg(feature = "parallel")]
    pub(crate) fn peek(&self, b: usize) -> (*const T, usize) {
        (self.buffer(b).cast_const(), self.fill[b])
    }

    /// Marks every buffer empty after its elements have been moved out via
    /// [`Buffers::peek`].
    #[cfg(feature = "parallel")]
    pub(crate) fn mark_empty(&mut self) {
        self.fill.fill(0);
    }

    /// Bucket `b`'s buffer and how many elements it holds, marking it empty:
    /// the caller takes over the elements.
    pub(crate) fn take(&mut self, b: usize) -> (*const T, usize) {
        let buffer = self.buffer(b);
        (buffer.cast_const(), mem::take(&mut self.fill[b]))
    }

    /// Moves every buffered element to `dst`, one buffer after another, and
    /// empties the buffers.
    ///
    /// # Safety
    ///
    /// `dst` must be valid for writes of as many elements as the buffers
    /// hold, uninitialized, and not overlap the buffers.
    pub(crate) unsafe fn drain_into(&mut self, dst: *mut T) {
        let mut moved = 0;
        for b in 0..self.fill.len() {
            let (buffer, count) = self.take(b);
            // SAFETY: per the contract; `moved + count` is at most the total.
            unsafe { ptr::copy_nonoverlapping(buffer, dst.add(moved), count) };
            moved += count;
        }
    }
}
