//! Phase 3 (phase 4 of the parallel sort): block permutation, shared by the
//! sequential sort (one task) and the parallel sort (one task per stripe).
//!
//! Every full block moves into its bucket's *area*: the blocks from
//! `ceil(start / B)` to `ceil(end / B)`, where `[start, end)` is the
//! bucket's final range and `B` the block size. An area can hold at least
//! `floor(size / B)` blocks, which is at least the bucket's block count (see
//! `local::classify`), so blocks never run out of room.
//!
//! Each bucket has two block pointers into its area, packed into one
//! `AtomicU64` (`write` in the high half, `read` in the low half):
//!
//! - blocks below `write` are placed;
//! - blocks in `[write, read)` are unprocessed (some bucket's full block,
//!   with its bucket in `ids`);
//! - slots from `read` to the end of the area are empty.
//!
//! A task takes a bucket's last unprocessed block into a swap buffer and
//! carries it to its destination bucket. If the destination's next slot
//! holds a block of some other bucket, it swaps that one out and carries it
//! next. If the slot is empty, it drops the block there and the chain ends.
//! Every block moves at most twice.
//!
//! One slot can extend past `len`: the last block of the last area, when
//! `len` is not a multiple of `B`. A block headed there goes to the overflow
//! buffer instead, and cleanup sorts it out.
//!
//! # Concurrency
//!
//! Several tasks can run at once, each starting at a different bucket. A
//! task *reads* a block by atomically decrementing `read` (if
//! `write < read`), and *writes* by atomically incrementing `write`. The
//! returned position is then exclusively the task's:
//!
//! - an unprocessed slot below the old `read`: no reader can claim it any
//!   more, because readers only take `read - 1 >= write`;
//! - an empty slot at or above `read`: but a reader may *still be copying*
//!   the block that was there. Each bucket counts the readers in the middle
//!   of a copy, incremented before `read` moves and decremented after the
//!   copy; a writer that lands on an empty slot waits until that count is
//!   zero. The reader it waits for is already copying, so it finishes
//!   without waiting on anything.
//!
//! All atomics use `SeqCst`. They are touched once per block, not per
//! element, and a lone task never contends, so their cost doesn't matter.
//!
//! Block ids are only read here, never written: a slot's id is read while
//! the slot is unprocessed, and placed slots are never read again.

use std::cell::Cell;
use std::hint;
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicU64, AtomicUsize};

/// Where block permutation left each bucket.
pub(crate) struct Placed<'a> {
    pub(crate) block_size: usize,
    /// As passed to [`BlockPermutation::new`].
    pub(crate) bucket_starts: &'a [usize],
    /// For each bucket, one past the last block (by block index) placed in
    /// its area.
    pub(crate) write: Vec<usize>,
    /// The bucket whose last block went to the overflow buffer, if any.
    pub(crate) overflow_bucket: Option<usize>,
}

/// A bucket's two block pointers, with the operations block permutation
/// needs. [`SharedPointers`] lets several tasks run at once;
/// [`LocalPointers`] is for a lone task, without atomics.
pub(crate) trait BucketPointers {
    fn new(write: usize, read: usize) -> Self;
    /// Claims the last unprocessed block, if any, and registers as a reader.
    /// Call [`BucketPointers::done_reading`] after copying it.
    fn claim_read(&self) -> Option<usize>;
    fn done_reading(&self);
    /// Claims the next write slot, returning it and whether it held an
    /// unprocessed block (rather than being empty).
    fn claim_write(&self) -> (usize, bool);
    /// Waits until no reader is copying out of this bucket.
    fn wait_for_readers(&self);
    /// The current write pointer.
    fn write(&self) -> usize;
}

/// Bucket pointers for concurrent tasks (see the module docs).
pub(crate) struct SharedPointers {
    /// `write << 32 | read`.
    packed: AtomicU64,
    /// Readers in the middle of copying a block out of this bucket.
    readers: AtomicUsize,
}

impl BucketPointers for SharedPointers {
    fn new(write: usize, read: usize) -> Self {
        SharedPointers {
            packed: AtomicU64::new(((write as u64) << 32) | read as u64),
            readers: AtomicUsize::new(0),
        }
    }

    fn claim_read(&self) -> Option<usize> {
        self.readers.fetch_add(1, SeqCst);
        let mut current = self.packed.load(SeqCst);
        loop {
            let (write, read) = (current >> 32, current & 0xFFFF_FFFF);
            if write >= read {
                self.readers.fetch_sub(1, SeqCst);
                return None;
            }
            match self
                .packed
                .compare_exchange_weak(current, current - 1, SeqCst, SeqCst)
            {
                Ok(_) => return Some(read as usize - 1),
                Err(actual) => current = actual,
            }
        }
    }

    fn done_reading(&self) {
        self.readers.fetch_sub(1, SeqCst);
    }

    fn claim_write(&self) -> (usize, bool) {
        let old = self.packed.fetch_add(1 << 32, SeqCst);
        let (write, read) = (old >> 32, old & 0xFFFF_FFFF);
        (write as usize, write < read)
    }

    fn wait_for_readers(&self) {
        let mut spins = 0u32;
        while self.readers.load(SeqCst) != 0 {
            if spins < 64 {
                hint::spin_loop();
                spins += 1;
            } else {
                std::thread::yield_now();
            }
        }
    }

    fn write(&self) -> usize {
        (self.packed.load(SeqCst) >> 32) as usize
    }
}

/// Bucket pointers for a lone task. Not `Sync`, so a permutation using
/// them can't be shared between threads. Atomic read-modify-writes cost a
/// few percent of sequential sorting time for large elements (small blocks).
pub(crate) struct LocalPointers {
    write: Cell<usize>,
    read: Cell<usize>,
}

impl BucketPointers for LocalPointers {
    fn new(write: usize, read: usize) -> Self {
        LocalPointers {
            write: Cell::new(write),
            read: Cell::new(read),
        }
    }

    fn claim_read(&self) -> Option<usize> {
        let read = self.read.get();
        (self.write.get() < read).then(|| {
            self.read.set(read - 1);
            read - 1
        })
    }

    fn done_reading(&self) {}

    fn claim_write(&self) -> (usize, bool) {
        let write = self.write.get();
        self.write.set(write + 1);
        (write, write < self.read.get())
    }

    fn wait_for_readers(&self) {}

    fn write(&self) -> usize {
        self.write.get()
    }
}

/// One block permutation in progress: create it, call [`run`] from one or
/// more tasks (concurrently or not), then [`finish`] it.
///
/// [`run`]: BlockPermutation::run
/// [`finish`]: BlockPermutation::finish
pub(crate) struct BlockPermutation<'a, 'i, T, P> {
    data: *mut T,
    len: usize,
    block_size: usize,
    bucket_starts: &'a [usize],
    ids: &'i [u16],
    overflow: *mut T,
    pointers: Vec<P>,
    /// `usize::MAX` until a block goes to the overflow buffer.
    overflow_bucket: AtomicUsize,
}

// SAFETY: tasks share `data` and `overflow`, but the claim protocol (module
// docs) gives each block copy exclusive access to its source and
// destination, provided the bucket pointers are shareable (`P: Sync`).
// Elements move between threads, hence `T: Send`.
unsafe impl<T: Send, P: Sync> Sync for BlockPermutation<'_, '_, T, P> {}

impl<'a, 'i, T, P: BucketPointers> BlockPermutation<'a, 'i, T, P> {
    /// Sets up the bucket pointers.
    ///
    /// # Safety
    ///
    /// `data[..len]` must be valid for reads and writes, and for each bucket
    /// `b` (with `[bucket_starts[b], bucket_starts[b + 1])` its final range),
    /// its area must hold full blocks from its start up to block `filled[b]`,
    /// with their buckets in `ids` (by block index), and be uninitialized
    /// after. No bucket may have more full blocks in total than its area
    /// holds. `overflow` must have room for one block. Until `finish`,
    /// nothing else may access `data[..len]` or `overflow`.
    pub(crate) unsafe fn new(
        data: *mut T,
        len: usize,
        block_size: usize,
        bucket_starts: &'a [usize],
        filled: &[usize],
        ids: &'i [u16],
        overflow: *mut T,
    ) -> Self {
        assert!(
            len / block_size < u32::MAX as usize,
            "too many blocks for 32-bit bucket pointers"
        );
        let area_start = |b: usize| bucket_starts[b].div_ceil(block_size);
        let pointers = (0..bucket_starts.len() - 1)
            .map(|b| P::new(area_start(b), filled[b]))
            .collect();
        BlockPermutation {
            data,
            len,
            block_size,
            bucket_starts,
            ids,
            overflow,
            pointers,
            overflow_bucket: AtomicUsize::new(usize::MAX),
        }
    }

    /// One task: processes every bucket, starting at `first_bucket` and
    /// wrapping around, until none has unprocessed blocks left. `swap` is
    /// this task's room for two blocks.
    pub(crate) fn run(&self, first_bucket: usize, swap: &mut [MaybeUninit<T>]) {
        let bs = self.block_size;
        let num_buckets = self.pointers.len();
        assert!(swap.len() >= 2 * bs, "swap space too small");
        let swap = swap.as_mut_ptr().cast::<T>();
        let ids = self.ids;
        let pointers = &self.pointers[..];
        let area_start = |b: usize| self.bucket_starts[b].div_ceil(bs);
        // Pointer arithmetic only; each copy below justifies its own bounds.
        let block = |slot: usize| self.data.wrapping_add(slot * bs);
        let swap_block = |which: usize| swap.wrapping_add(which * bs);

        for primary in (first_bucket..num_buckets).chain(0..first_bucket) {
            while let Some(slot) = pointers[primary].claim_read() {
                let mut current = 0;
                // SAFETY: we claimed `slot`, an unprocessed full block; no
                // one else reads or writes it until we call `done_reading`.
                unsafe { ptr::copy_nonoverlapping(block(slot), swap_block(current), bs) };
                let mut dest = ids[slot] as usize;
                pointers[primary].done_reading();

                loop {
                    let (slot, unprocessed) = pointers[dest].claim_write();
                    if unprocessed {
                        if ids[slot] as usize == dest {
                            // Already in the right bucket.
                            continue;
                        }
                        let other = 1 - current;
                        // SAFETY: the slot is ours (see module docs) and
                        // holds a full block: swap it out, ours in.
                        unsafe {
                            ptr::copy_nonoverlapping(block(slot), swap_block(other), bs);
                            ptr::copy_nonoverlapping(swap_block(current), block(slot), bs);
                        }
                        dest = ids[slot] as usize;
                        current = other;
                    } else {
                        // An empty slot. It's in `dest`'s area because no
                        // bucket has more blocks than its area holds; checked
                        // anyway, since a violation would write out of bounds.
                        assert!(
                            slot < area_start(dest + 1),
                            "bucket {dest} overflowed its area"
                        );
                        pointers[dest].wait_for_readers();
                        if (slot + 1) * bs > self.len {
                            let previous = self.overflow_bucket.compare_exchange(
                                usize::MAX,
                                dest,
                                SeqCst,
                                SeqCst,
                            );
                            assert!(previous.is_ok(), "second overflow block");
                            // SAFETY: only one block overflows, so the
                            // overflow buffer is ours and empty.
                            unsafe {
                                ptr::copy_nonoverlapping(swap_block(current), self.overflow, bs)
                            };
                        } else {
                            // SAFETY: the slot is empty, ours, within
                            // `data[..len]`, and no one is copying out of it
                            // any more.
                            unsafe {
                                ptr::copy_nonoverlapping(swap_block(current), block(slot), bs)
                            };
                        }
                        break;
                    }
                }
            }
        }
    }

    /// Ends the permutation, once every task has returned from `run`.
    pub(crate) fn finish(self) -> Placed<'a> {
        let overflow_bucket = self.overflow_bucket.into_inner();
        Placed {
            block_size: self.block_size,
            bucket_starts: self.bucket_starts,
            write: self.pointers.iter().map(P::write).collect(),
            overflow_bucket: (overflow_bucket != usize::MAX).then_some(overflow_bucket),
        }
    }
}
