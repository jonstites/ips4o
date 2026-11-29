//! Phases 1 and 6: taking the splitters out of the slice, and putting them
//! back between the buckets.

use std::cmp::Ordering;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ptr;

use super::Buckets;
use crate::classifier::{BucketLayout, Classifier, select_splitters};
use crate::config::Config;
use crate::util::{AbortOnUnwind, Rng};

/// Owns the splitters during phases 1 and 2, while the comparator can still
/// panic. If dropped, it writes them back into the slots they came from;
/// once local classification succeeds, [`SplitterGuard::commit`] hands them
/// off to phases 3–6 as a [`Splitters`].
///
/// The guard borrows the slice, so while it lives, the slice is only
/// reachable through the guard and the data pointer [`SplitterGuard::select`]
/// returned.
pub(crate) struct SplitterGuard<'a, T> {
    classifier: ManuallyDrop<Classifier<T>>,
    /// The `m` uninitialized slots at the front of the slice.
    slots: *mut T,
    slice: PhantomData<&'a mut [T]>,
}

impl<'a, T> SplitterGuard<'a, T> {
    /// Phase 1: picks the splitters of `v` (see [`select_splitters`]) and
    /// moves them out of `v[..m]` into a classifier, leaving `v[..m]`
    /// uninitialized until the guard is consumed or dropped.
    ///
    /// Returns the guard, and the rest of the slice `v[m..]` as a pointer and
    /// length: the data the step partitions. The pointer is valid for reads
    /// and writes while the guard (or the [`Splitters`] it commits to) lives.
    ///
    /// Requires `v.len() > base_case_size::<T, C>()`.
    pub(crate) fn select<F, C>(
        v: &'a mut [T],
        compare: &mut F,
        rng: &mut Rng,
    ) -> (Self, *mut T, usize)
    where
        F: FnMut(&T, &T) -> Ordering,
        C: Config,
    {
        let layout = select_splitters::<T, F, C>(v, compare, rng);
        let m = layout.num_splitters();
        let len = v.len() - m;
        let base = v.as_mut_ptr();
        let mut sorted = Vec::with_capacity(m);
        // Nothing here calls user code; the bomb turns an internal panic
        // into an abort while the splitters exist only in `sorted`.
        let bomb = AbortOnUnwind;
        // SAFETY: `select_splitters` put the `m` sorted splitters in
        // `v[..m]`, and `sorted` has room for `m`. Ownership moves to
        // `sorted`; `v[..m]` counts as uninitialized from here on, and only
        // the guard, which borrows `v`, touches it again.
        unsafe {
            ptr::copy_nonoverlapping(base, sorted.as_mut_ptr(), m);
            sorted.set_len(m);
        }
        let guard = SplitterGuard {
            classifier: ManuallyDrop::new(Classifier::new(sorted, layout.has_equal_buckets())),
            slots: base,
            slice: PhantomData,
        };
        bomb.defuse();
        // SAFETY: `m <= v.len()`.
        let data = unsafe { base.add(m) };
        (guard, data, len)
    }

    pub(crate) fn classifier(&self) -> &Classifier<T> {
        &self.classifier
    }

    /// Disarms the restore-on-drop guard and hands the splitters off to
    /// phases 3–6. From here on, dropping the returned [`Splitters`] aborts
    /// the process until [`Splitters::reinsert`] puts them back.
    pub(crate) fn commit(self) -> Splitters<'a, T> {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is never dropped, so the classifier is taken once.
        let classifier = unsafe { ManuallyDrop::take(&mut this.classifier) };
        Splitters {
            bomb: AbortOnUnwind,
            classifier,
            slots: this.slots,
            slice: PhantomData,
        }
    }
}

impl<T> Drop for SplitterGuard<'_, T> {
    fn drop(&mut self) {
        // SAFETY: drop runs once, and `commit` forgets `self`, so this is
        // the only take.
        let classifier = unsafe { ManuallyDrop::take(&mut self.classifier) };
        for (i, splitter) in classifier.into_sorted_splitters().into_iter().enumerate() {
            // SAFETY: `slots` has room for exactly the `m` splitters, and
            // those slots are uninitialized.
            unsafe { self.slots.add(i).write(splitter) };
        }
    }
}

/// Holds the splitters during phases 3–6, after local classification has
/// succeeded.
///
/// Unlike [`SplitterGuard`], dropping this aborts the process: phases 3–6
/// never call user code and move elements in place, so an unwind means an
/// internal invariant broke and restoring the splitters to `v[..m]` would
/// overwrite half-moved data. [`Splitters::reinsert`] puts the splitters
/// back between the buckets and disarms the abort.
pub(crate) struct Splitters<'a, T> {
    // First field: drops first on unwind, aborting before anything else
    // touches half-moved state.
    bomb: AbortOnUnwind,
    classifier: Classifier<T>,
    slots: *mut T,
    slice: PhantomData<&'a mut [T]>,
}

impl<T> Splitters<'_, T> {
    /// Phase 6: puts the splitters back, each right after the bucket
    /// [`BucketLayout::splitter_after`] names, and disarms the abort.
    ///
    /// # Safety
    ///
    /// The data must be fully partitioned, laid out as `buckets` says.
    pub(crate) unsafe fn reinsert(self, buckets: &Buckets) {
        let Splitters {
            bomb,
            classifier,
            slots,
            slice: _,
        } = self;
        let layout = classifier.layout();
        // SAFETY: per the contract, and the slots are the splitters' hole.
        unsafe {
            reinsert_splitters(
                slots,
                layout.num_splitters(),
                buckets,
                classifier.into_sorted_splitters(),
                layout,
            )
        };
        bomb.defuse();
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
/// partitioned data, laid out as `buckets` says. `splitters` must be the
/// `num_splitters` splitters in sorted order.
unsafe fn reinsert_splitters<T>(
    base: *mut T,
    num_splitters: usize,
    buckets: &Buckets,
    splitters: Vec<T>,
    layout: BucketLayout,
) {
    assert_eq!(splitters.len(), num_splitters);
    let mut splitters = splitters.into_iter();
    // Holes occupy `[hole, hole + holes)`, directly before the next bucket.
    let mut hole = 0;
    let mut holes = num_splitters;

    for bucket in 0..layout.num_buckets() {
        let size = buckets.range(bucket).len();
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
