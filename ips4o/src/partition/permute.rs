//! Phase 4: block permutation, shared by the sequential sort (one task)
//! and the parallel sort (one task per stripe).
//!
//! Every full block moves into its bucket's *area* (see [`Buckets`]), the
//! blocks that begin inside the bucket's final range. Each area has room
//! for all of its bucket's blocks.
//!
//! Each bucket has two block pointers into its area (plain `Cell`s for a
//! lone sequential task, or packed into one `AtomicU64` with a reader count
//! for concurrent tasks):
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
//! One slot can extend past the data: the last block of the last area, when
//! the length is not a multiple of the block size. A block headed there
//! goes to the overflow buffer instead, and cleanup sorts it out.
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
//! In `SharedPointers`, all atomics use `SeqCst`. They are touched once per
//! block, not per element, so the ordering cost doesn't matter next to moving
//! blocks across threads (the lone sequential task uses [`LocalPointers`]
//! instead).
//!
//! Block ids are only read here, never written: a slot's id is read while
//! the slot is unprocessed, and placed slots are never read again.

use std::cell::Cell;
#[cfg(feature = "parallel")]
use std::hint;
use std::mem::MaybeUninit;
use std::ptr;
#[cfg(feature = "parallel")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;

use super::Buckets;

/// Where block permutation left each bucket.
pub(crate) struct Placed<'a> {
    /// As passed to [`BlockPermutation::new`].
    pub(crate) buckets: &'a Buckets,
    /// For each bucket, one past the last block (by block index) placed in
    /// its area.
    pub(crate) write: Vec<usize>,
    /// The bucket whose last block went to the overflow buffer, if any.
    pub(crate) overflow_bucket: Option<usize>,
}

/// A bucket's two block pointers, with the operations block permutation
/// needs. `SharedPointers` lets several tasks run at once; [`LocalPointers`]
/// is for a lone task, without atomics.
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
#[cfg(feature = "parallel")]
pub(crate) struct SharedPointers {
    /// `write << 32 | read`.
    packed: AtomicU64,
    /// Readers in the middle of copying a block out of this bucket.
    readers: AtomicUsize,
}

#[cfg(feature = "parallel")]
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
    buckets: &'a Buckets,
    ids: &'i [u16],
    overflow: *mut T,
    pointers: Vec<P>,
    /// The bucket whose block went to the overflow buffer, or
    /// [`NO_OVERFLOW`].
    overflow_bucket: AtomicUsize,
}

/// `overflow_bucket` until a block goes to the overflow buffer.
const NO_OVERFLOW: usize = usize::MAX;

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
    /// With `len = buckets.total_len()`, `data[..len]` must be valid for
    /// reads and writes, and each bucket `b`'s area must hold full blocks
    /// from its start up to block `filled[b]`, with their buckets in `ids`
    /// (by block index), and be uninitialized after. No bucket may have more
    /// full blocks in total than its area holds. `overflow` must have room
    /// for one block. Until `finish`, nothing else may access `data[..len]`
    /// or `overflow`.
    pub(crate) unsafe fn new(
        data: *mut T,
        buckets: &'a Buckets,
        filled: &[usize],
        ids: &'i [u16],
        overflow: *mut T,
    ) -> Self {
        assert!(
            buckets.total_len().div_ceil(buckets.block_size()) <= u32::MAX as usize,
            "too many blocks for 32-bit bucket pointers"
        );
        let pointers = (0..buckets.num_buckets())
            .map(|b| P::new(buckets.area(b).start, filled[b]))
            .collect();
        BlockPermutation {
            data,
            buckets,
            ids,
            overflow,
            pointers,
            overflow_bucket: AtomicUsize::new(NO_OVERFLOW),
        }
    }

    /// One task: processes every bucket, starting at `first_bucket` and
    /// wrapping around, until none has unprocessed blocks left. `swap` is
    /// this task's room for two blocks.
    pub(crate) fn run(&self, first_bucket: usize, swap: &mut [MaybeUninit<T>]) {
        let bs = self.buckets.block_size();
        assert!(swap.len() >= 2 * bs, "swap space too small");
        let swap = swap.as_mut_ptr().cast::<T>();
        let num_buckets = self.pointers.len();
        for primary in (first_bucket..num_buckets).chain(0..first_bucket) {
            let pointers = &self.pointers[primary];
            while let Some(slot) = pointers.claim_read() {
                // SAFETY: we claimed `slot`, an unprocessed full block; no
                // one else reads or writes it until we call `done_reading`.
                unsafe { ptr::copy_nonoverlapping(self.block(slot), swap, bs) };
                pointers.done_reading();
                // SAFETY: `swap` has room for two blocks, the first holding
                // the block just read from `slot`.
                unsafe { self.carry(swap, self.ids[slot] as usize) };
            }
        }
    }

    /// Carries the block in the first half of `swap` to bucket `dest`: it
    /// swaps out the block in `dest`'s next unprocessed slot (unless that
    /// one is already in place) and carries that block on, alternating
    /// between the halves of `swap`, until a block lands in an empty slot.
    ///
    /// # Safety
    ///
    /// `swap` must have room for two blocks, the first holding a full
    /// block of bucket `dest` that is not in `data` any more.
    unsafe fn carry(&self, swap: *mut T, mut dest: usize) {
        let bs = self.buckets.block_size();
        let swap_block = |which: usize| swap.wrapping_add(which * bs);
        let mut current = 0;
        loop {
            let (slot, unprocessed) = self.pointers[dest].claim_write();
            if !unprocessed {
                // An empty slot. It's in `dest`'s area because no bucket
                // has more blocks than its area holds; checked anyway,
                // since a violation would write out of bounds.
                assert!(
                    slot < self.buckets.area(dest).end,
                    "bucket {dest} overflowed its area"
                );
                self.pointers[dest].wait_for_readers();
                if (slot + 1) * bs > self.buckets.total_len() {
                    let previous =
                        self.overflow_bucket
                            .compare_exchange(NO_OVERFLOW, dest, SeqCst, SeqCst);
                    assert!(previous.is_ok(), "second overflow block");
                    // SAFETY: only one block overflows, so the overflow
                    // buffer is ours and empty.
                    unsafe { ptr::copy_nonoverlapping(swap_block(current), self.overflow, bs) };
                } else {
                    // SAFETY: the slot is empty, ours, within
                    // `data[..len]`, and no one is copying out of it any
                    // more.
                    unsafe { ptr::copy_nonoverlapping(swap_block(current), self.block(slot), bs) };
                }
                return;
            }
            if self.ids[slot] as usize == dest {
                // Already in the right bucket.
                continue;
            }
            let other = 1 - current;
            // SAFETY: the slot is ours (see module docs) and holds a full
            // block: swap it out, ours in.
            unsafe {
                ptr::copy_nonoverlapping(self.block(slot), swap_block(other), bs);
                ptr::copy_nonoverlapping(swap_block(current), self.block(slot), bs);
            }
            dest = self.ids[slot] as usize;
            current = other;
        }
    }

    /// The start of block `slot` in `data`. Pointer arithmetic only; each
    /// copy justifies its own bounds.
    fn block(&self, slot: usize) -> *mut T {
        self.data.wrapping_add(slot * self.buckets.block_size())
    }

    /// Ends the permutation, once every task has returned from `run`.
    pub(crate) fn finish(self) -> Placed<'a> {
        let overflow_bucket = self.overflow_bucket.into_inner();
        Placed {
            buckets: self.buckets,
            write: self.pointers.iter().map(P::write).collect(),
            overflow_bucket: (overflow_bucket != NO_OVERFLOW).then_some(overflow_bucket),
        }
    }
}
