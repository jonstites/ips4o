//! The parallel sort, on rayon (on scoped threads under Miri; see
//! [`tasks`]).
//!
//! A parallel partitioning step ([`partition()`]) runs the phases of
//! [`crate::partition`] with the work split across `t` *stripes*
//! (block-aligned slices of the input) and tasks:
//!
//! 1. **Splitters**, sequentially, as in the sequential sort.
//! 2. **Local classification**, one task per stripe, each with its own
//!    buffers (`partition::local::classify` on the stripe; see
//!    [`classify_stripes`]).
//! 3. **Bookkeeping**, sequentially: bucket sizes, and within each bucket's
//!    area, full blocks moved to the front over the gaps that stripes left
//!    (see [`compact_areas`]).
//! 4. **Block permutation**, `t` tasks sharing atomic bucket pointers
//!    (`partition::permute`).
//! 5. **Cleanup**, parallel over buckets ([`cleanup`]).
//! 6. **Splitter reinsertion**, sequentially.
//!
//! Then the buckets are sorted in parallel: ones holding at least about 1.5
//! threads' shares of the input with another parallel partitioning step,
//! the rest with the sequential sort (see [`recurse`]).
//!
//! Each phase is one [`tasks::for_each`], which returns when all of its
//! tasks have finished: that is the barrier. No task ever waits for a task
//! that hasn't started; the one wait inside a phase (in block permutation)
//! is on a copy already in progress.
//!
//! # Panic safety
//!
//! As in the sequential sort, only phases 1 and 2 call the comparator. In
//! phase 2, a stripe whose task panics restores itself (its own guard).
//! `tasks::for_each` runs every started task to completion before passing
//! the panic on; [`classify_stripes`] catches it, restores the stripes that
//! finished ([`restore_stripe`]), and resumes unwinding, which lets the
//! splitter guard put the splitters back. Phases 3-6 abort on unwind.

mod cleanup;
mod tasks;

use std::cmp::Ordering;
use std::mem;
use std::panic::{self, AssertUnwindSafe};
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use crate::classifier::{Classifier, select_splitters};
use crate::config::{Config, base_case_size, block_size};
use crate::partition::permute::{BlockPermutation, SharedPointers};
use crate::partition::{self, Partition, Scratch, SplitterGuard, local};
use crate::sequential;
use crate::util::{AbortOnUnwind, Rng};

/// A raw pointer that may cross threads. Every use documents why the
/// accesses from different threads don't conflict.
pub(crate) struct SendPtr<T>(pub(crate) *mut T);

impl<T> SendPtr<T> {
    /// Use this rather than `.0` in closures: a closure that mentions `.0`
    /// captures the raw pointer itself, which isn't `Send`.
    pub(crate) fn get(&self) -> *mut T {
        self.0
    }
}

impl<T> Clone for SendPtr<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T> Copy for SendPtr<T> {}
// SAFETY: the pointer only moves `T`s between threads (needs `T: Send`);
// each use site keeps the accesses disjoint or synchronized.
unsafe impl<T: Send> Send for SendPtr<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Sync for SendPtr<T> {}

/// Scratch space shared by all tasks of one parallel sort. A stripe or a
/// sequentially sorted bucket takes a `Scratch` and gives it back when done,
/// so buffers are allocated once per sort, not once per partitioning step
/// (which cost tens of thousands of page faults per large sort).
pub(crate) struct ScratchPool<T> {
    block_size: usize,
    free: Mutex<Vec<Scratch<T>>>,
}

impl<T> ScratchPool<T> {
    pub(crate) fn new(block_size: usize) -> Self {
        ScratchPool {
            block_size,
            free: Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> Scratch<T> {
        let free = self.free.lock().unwrap_or_else(|e| e.into_inner()).pop();
        free.unwrap_or_else(|| Scratch::new(self.block_size))
    }

    /// Returns `scratch`, whose buffers must be empty.
    fn give(&self, scratch: Scratch<T>) {
        self.free
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(scratch);
    }
}

/// Sorts `v` in parallel on the current rayon pool.
pub(crate) fn sort<T, F, C>(v: &mut [T], compare: &F, seed: u64)
where
    T: Send + Sync,
    F: Fn(&T, &T) -> Ordering + Sync,
    C: Config,
{
    if mem::size_of::<T>() == 0 || v.len() < 2 {
        return;
    }
    if sort_if_presorted::<T, F, C>(v, compare) {
        return;
    }
    let depth_limit = 2 * v.len().ilog2();
    let pool = ScratchPool::new(block_size::<T, C>());
    // One thread's share of the input (see `recurse`).
    let share = v.len().div_ceil(tasks::num_threads());
    recurse::<T, F, C>(v, compare, seed, depth_limit, share, &pool);
}

/// Pairs checked sequentially before [`sort_if_presorted`] spawns tasks.
/// Unsorted input almost always fails within a few comparisons, so it
/// never pays for spawning.
const PRESORTED_PREFIX: usize = 64;

/// Pairs each task checks between looks at the shared stop flag.
const PRESORTED_PIECE: usize = 1024;

/// [`sequential::sort_if_presorted`], with the scan and the reversal split
/// across threads: same result, and the same comparisons (each adjacent
/// pair once, plus one to pick the direction) when the input is presorted.
/// Unsorted input stops early: a short sequential prefix, then each task
/// stops at its first pair out of order, or soon after another task's.
///
/// Panic-safe: only compares, and reverses with swaps.
pub(crate) fn sort_if_presorted<T, F, C>(v: &mut [T], compare: &F) -> bool
where
    T: Send + Sync,
    F: Fn(&T, &T) -> Ordering + Sync,
    C: Config,
{
    let n = v.len();
    let tasks = stripes_for::<C>(n);
    if tasks < 2 || n <= PRESORTED_PREFIX {
        return sequential::sort_if_presorted(v, &mut |a, b| compare(a, b));
    }
    let descending = compare(&v[n - 1], &v[0]) == Ordering::Less;
    let in_order = |w: &[T]| {
        if descending {
            compare(&w[0], &w[1]) != Ordering::Less
        } else {
            compare(&w[1], &w[0]) != Ordering::Less
        }
    };
    if !v[..PRESORTED_PREFIX].windows(2).all(in_order) {
        return false;
    }

    // The pairs from `PRESORTED_PREFIX - 1` on, split into `tasks` ranges
    // of pair indices. A task's slice extends one element past its range,
    // so the pair across each boundary is checked once.
    let rest = &v[PRESORTED_PREFIX - 1..];
    let pairs = rest.len() - 1;
    let per_task = pairs.div_ceil(tasks);
    let out_of_order = AtomicBool::new(false);
    tasks::for_each((0..pairs).step_by(per_task).collect(), |start: usize| {
        let end = (start + per_task).min(pairs);
        // Pairs `i..j` are the windows of `rest[i..=j]`.
        let mut i = start;
        while i < end {
            if out_of_order.load(Relaxed) {
                return;
            }
            let j = (i + PRESORTED_PIECE).min(end);
            if !rest[i..=j].windows(2).all(in_order) {
                out_of_order.store(true, Relaxed);
                return;
            }
            i = j;
        }
    });
    if out_of_order.into_inner() {
        return false;
    }
    if descending {
        reverse(v, tasks);
    }
    true
}

/// Reverses `v` in parallel, as `tasks` pairs of chunks swapped end to end.
fn reverse<T: Send>(v: &mut [T], tasks: usize) {
    let half = v.len() / 2;
    let (front, rest) = v.split_at_mut(half);
    // The middle element of an odd-length slice stays put.
    let skip = rest.len() - half;
    let back = &mut rest[skip..];
    let chunk = half.div_ceil(tasks);
    // Front chunk `k` holds `front[k * chunk..]`; its mirror is the `k`-th
    // chunk from the end of `back`, of the same length.
    let pairs = front
        .chunks_mut(chunk)
        .zip(back.rchunks_mut(chunk))
        .collect();
    tasks::for_each(pairs, |(x, y): (&mut [T], &mut [T])| {
        for (a, b) in x.iter_mut().zip(y.iter_mut().rev()) {
            mem::swap(a, b);
        }
    });
}

/// Number of stripes to partition `len` elements with: one per thread, but
/// at least `PAR_MIN_STRIPE` elements each. Below 2, sort sequentially.
fn stripes_for<C: Config>(len: usize) -> usize {
    tasks::num_threads().min(len / C::PAR_MIN_STRIPE)
}

/// Sorts `v`: with a parallel partitioning step and parallel recursion if
/// it is big enough, else sequentially.
///
/// `share` is one thread's share of the whole input. A bucket gets about one
/// stripe (thread) per share it holds, as in C++ IPS⁴o, so a bucket smaller
/// than about 1.5 shares is sorted sequentially. By then all threads are
/// busy with buckets anyway; a parallel step per bucket would only add
/// phase barriers (2²² u64 with many duplicates sorted 2x slower when every
/// bucket over `2 * PAR_MIN_STRIPE` got one).
fn recurse<T, F, C>(
    v: &mut [T],
    compare: &F,
    seed: u64,
    depth_limit: u32,
    share: usize,
    pool: &ScratchPool<T>,
) where
    T: Send + Sync,
    F: Fn(&T, &T) -> Ordering + Sync,
    C: Config,
{
    let stripes = stripes_for::<C>(v.len()).min((v.len() + share / 2) / share);
    if stripes < 2 || depth_limit == 0 || v.len() <= base_case_size::<T, C>() {
        let mut scratch = pool.take();
        sequential::sort_unchecked_with::<T, _, C>(
            v,
            &mut |a, b| compare(a, b),
            seed,
            depth_limit,
            &mut scratch,
        );
        pool.give(scratch);
        return;
    }

    let mut rng = Rng::new(seed);
    let part = partition::<T, F, C>(v, compare, &mut rng, stripes, pool);

    // Cut `v` into the disjoint buckets that still need sorting.
    let mut buckets = Vec::new();
    let mut rest = v;
    let mut consumed = 0;
    for range in part.buckets_to_sort() {
        let (_, tail) = mem::take(&mut rest).split_at_mut(range.start - consumed);
        let (bucket, tail) = tail.split_at_mut(range.len());
        rest = tail;
        consumed = range.end;
        buckets.push((bucket, rng.next_u64()));
    }

    tasks::for_each(buckets, |(bucket, seed)| {
        recurse::<T, F, C>(bucket, compare, seed, depth_limit - 1, share, pool)
    });
}

/// One parallel partitioning step over at most `stripes` stripes (fewer if
/// the input has fewer blocks). Same result layout as
/// `sequential::partition`: with the same `rng`, it picks the same splitters
/// and produces the same buckets.
pub(crate) fn partition<T, F, C>(
    v: &mut [T],
    compare: &F,
    rng: &mut Rng,
    stripes: usize,
    pool: &ScratchPool<T>,
) -> Partition
where
    T: Send + Sync,
    F: Fn(&T, &T) -> Ordering + Sync,
    C: Config,
{
    // Phase 1: splitters (only swaps, so panics are harmless).
    let layout = select_splitters::<T, _, C>(v, &mut |a, b| compare(a, b), rng);
    let m = layout.num_splitters();
    let n = v.len();
    let num_buckets = layout.num_buckets();
    let bs = block_size::<T, C>();
    // From here on, all access goes through `base`, until we return.
    let base = v.as_mut_ptr();
    // SAFETY: as in `sequential::partition`.
    let splitters = unsafe { SplitterGuard::take(base, layout) };

    // SAFETY: `m <= n`.
    let data = SendPtr(unsafe { base.add(m) });
    let len = n - m;
    // Block-aligned stripes; the last one takes the remainder.
    let stripe_len = len.div_ceil(stripes).div_ceil(bs) * bs;
    let stripes = len.div_ceil(stripe_len);

    // Phase 2: classify the stripes in parallel. If the comparator panics,
    // the stripes are restored, and the splitter guard puts the splitters
    // back while unwinding.
    let mut scratches: Vec<Scratch<T>> = (0..stripes).map(|_| pool.take()).collect();
    // SAFETY: `data[..len]` is the initialized rest of `v`, and only this
    // call touches it.
    let written = unsafe {
        classify_stripes(
            data,
            len,
            stripe_len,
            splitters.classifier(),
            compare,
            &mut scratches,
        )
    };

    // Phases 3-6 never call the comparator and must not unwind.
    let bomb = AbortOnUnwind;

    // Phase 3: bucket sizes, the global block ids, and compacted areas.
    let mut sizes = vec![0; num_buckets];
    for scratch in &scratches {
        for (total, &size) in sizes.iter_mut().zip(&scratch.bucket_sizes) {
            *total += size;
        }
    }
    let bucket_starts = partition::bucket_starts(&sizes, len);

    let mut ids = vec![0u16; len / bs];
    for (i, scratch) in scratches.iter().enumerate() {
        let first = i * stripe_len / bs;
        let count = written[i] / bs;
        ids[first..first + count].copy_from_slice(&scratch.block_ids[..count]);
    }
    let full = |block: usize| {
        let stripe = block * bs / stripe_len;
        block * bs < stripe * stripe_len + written[stripe]
    };
    // SAFETY: the state `local::classify` leaves in each stripe.
    let filled = unsafe { compact_areas(data.get(), len, bs, &bucket_starts, &mut ids, full) };

    // Phase 4: block permutation, one task per stripe, each with its
    // stripe's swap blocks. The first stripe's overflow block serves them all.
    let overflow = SendPtr(scratches[0].overflow_ptr());
    // SAFETY: areas hold their full blocks at the front (`filled`), ids
    // describe them, and the rest of each area is empty. Each bucket's
    // blocks fit in its area (see `local::classify`).
    let permutation = unsafe {
        BlockPermutation::<_, SharedPointers>::new(
            data.get(),
            len,
            bs,
            &bucket_starts,
            &filled,
            &ids,
            overflow.get(),
        )
    };
    let swaps = scratches.iter_mut().map(|s| &mut s.swap[..]);
    tasks::for_each(swaps.enumerate().collect(), |(task, swap)| {
        permutation.run(task * num_buckets / stripes, swap);
    });
    let placed = permutation.finish();

    // Phase 5: cleanup.
    let buffers: Vec<SendPtr<T>> = scratches
        .iter_mut()
        .map(|s| SendPtr(s.buffers_ptr()))
        .collect();
    let fills: Vec<&[usize]> = scratches.iter().map(|s| &s.buffer_fill[..]).collect();
    // SAFETY: the state block permutation leaves, with every stripe's buffers.
    unsafe { cleanup::cleanup(data, &placed, overflow, &buffers, &fills) };

    // Phase 6: splitters back between the buckets.
    // SAFETY: `data` is fully partitioned, with bucket sizes from
    // `bucket_starts`.
    unsafe { splitters.reinsert(&bucket_starts) };
    bomb.defuse();

    // The buffers are empty again; keep them for the next step.
    for scratch in scratches {
        pool.give(scratch);
    }
    Partition {
        layout,
        bucket_starts,
    }
}

/// Phase 2: local classification of each stripe of `data[..len]` (all
/// `stripe_len` long but the last), in parallel, one task and scratch per
/// stripe. Returns `written` for each stripe (see `local::classify`).
///
/// If the comparator panics, every stripe is restored to a permutation of
/// its contents before the panic resumes: a stripe whose own task panicked
/// restores itself, finished stripes are restored here
/// ([`restore_stripe`]), and unstarted ones were never touched.
///
/// # Safety
///
/// `data[..len]` must be initialized and not accessed by anything else
/// during the call. `scratches` must have one scratch per stripe, with empty
/// buffers.
unsafe fn classify_stripes<T, F>(
    data: SendPtr<T>,
    len: usize,
    stripe_len: usize,
    classifier: &Classifier<T>,
    compare: &F,
    scratches: &mut [Scratch<T>],
) -> Vec<usize>
where
    T: Send + Sync,
    F: Fn(&T, &T) -> Ordering + Sync,
{
    let stripes = scratches.len();
    let num_buckets = classifier.layout().num_buckets();
    let mut written = vec![0; stripes];
    let mut done = vec![false; stripes];
    let classified = panic::catch_unwind(AssertUnwindSafe(|| {
        let jobs = scratches.iter_mut().zip(&mut written).zip(&mut done);
        tasks::for_each(
            jobs.enumerate().collect(),
            |(i, ((scratch, written), done))| {
                let start = i * stripe_len;
                let stripe = stripe_len.min(len - start);
                scratch.prepare(num_buckets, stripe);
                // SAFETY: stripes are disjoint parts of `data`, each
                // initialized; this task is the only one touching stripe `i`
                // and `scratch`.
                *written = unsafe {
                    local::classify(
                        data.get().add(start),
                        stripe,
                        classifier,
                        &mut |a, b| compare(a, b),
                        scratch,
                    )
                };
                *done = true;
            },
        )
    }));
    if let Err(payload) = classified {
        // `tasks::for_each` has returned, so no task touches the stripes
        // now.
        for i in (0..stripes).filter(|&i| done[i]) {
            // SAFETY: stripe `i` finished local classification, so it and
            // its scratch are in the state `restore_stripe` expects.
            unsafe {
                restore_stripe(
                    data.get().add(i * stripe_len),
                    written[i],
                    &mut scratches[i],
                )
            };
        }
        panic::resume_unwind(payload);
    }
    written
}

/// Within each bucket's area, moves the full blocks to the front, so that
/// each area is `[full blocks | empty]` as block permutation expects. After
/// local classification, full blocks only sit at the start of each stripe,
/// so an area spanning a stripe boundary has a gap in the middle. Returns,
/// for each bucket, the end of its full blocks (a block index).
///
/// `full(block)` says whether a block position holds a full block.
///
/// # Safety
///
/// `data[..len]` as local classification leaves it in every stripe, with
/// `ids` the bucket of each full block (by global block position).
unsafe fn compact_areas<T>(
    data: *mut T,
    len: usize,
    bs: usize,
    bucket_starts: &[usize],
    ids: &mut [u16],
    full: impl Fn(usize) -> bool,
) -> Vec<usize> {
    let num_buckets = bucket_starts.len() - 1;
    let blocks = len / bs;
    (0..num_buckets)
        .map(|b| {
            let lo = bucket_starts[b].div_ceil(bs);
            let hi = bucket_starts[b + 1].div_ceil(bs).min(blocks);
            let mut write = lo;
            for block in lo..hi {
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

/// Undoes local classification for a stripe that finished it: its holes
/// start at `written`, and its buffers hold exactly enough elements to fill
/// them. (A stripe whose own task panicked restored itself already, and an
/// unstarted stripe was never touched.)
///
/// # Safety
///
/// `stripe` and `scratch` must be in the state `local::classify` returns.
unsafe fn restore_stripe<T>(stripe: *mut T, written: usize, scratch: &mut Scratch<T>) {
    let bs = scratch.block_size;
    let buffers = scratch.buffers_ptr();
    let mut hole = written;
    for (bucket, fill) in scratch.buffer_fill.iter_mut().enumerate() {
        // SAFETY: the holes number exactly as many as the buffered elements.
        unsafe { ptr::copy_nonoverlapping(buffers.add(bucket * bs), stripe.add(hole), *fill) };
        hole += *fill;
        *fill = 0;
    }
}
