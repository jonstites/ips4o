//! Phases 1 and 6: taking the splitters out of the slice, and putting them
//! back between the buckets.

use std::mem::ManuallyDrop;
use std::ptr;

use crate::classifier::{BucketLayout, Classifier};
use crate::util::AbortOnUnwind;

/// Owns the splitters while they are out of the slice: phases 1 to 6 of a
/// partitioning step. If dropped (that is, if the comparator panics during
/// local classification), it writes them back into the slots they came
/// from; on success, [`SplitterGuard::reinsert`] puts them between the
/// buckets instead.
pub(crate) struct SplitterGuard<T> {
    classifier: ManuallyDrop<Classifier<T>>,
    /// The `m` uninitialized slots at the front of the slice.
    slots: *mut T,
}

impl<T> SplitterGuard<T> {
    /// Moves the `m = layout.num_splitters()` splitters out of `base[..m]`
    /// into a classifier. `base[..m]` is uninitialized until the guard is
    /// consumed or dropped.
    ///
    /// # Safety
    ///
    /// `base[..m]` must hold the splitters in sorted order, be valid for
    /// reads and writes, and not be accessed by anything else until the
    /// guard is consumed or dropped.
    pub(crate) unsafe fn take(base: *mut T, layout: BucketLayout) -> Self {
        let m = layout.num_splitters();
        let mut sorted = Vec::with_capacity(m);
        // Nothing here calls user code; the bomb turns an internal panic
        // into an abort while the splitters exist only in `sorted`.
        let bomb = AbortOnUnwind;
        // SAFETY: `base[..m]` holds `m` initialized elements, and `sorted`
        // has room for `m`. Ownership moves to `sorted`; `base[..m]` counts
        // as uninitialized from here on.
        unsafe {
            ptr::copy_nonoverlapping(base, sorted.as_mut_ptr(), m);
            sorted.set_len(m);
        }
        let guard = SplitterGuard {
            classifier: ManuallyDrop::new(Classifier::new(sorted, layout.has_equal_buckets())),
            slots: base,
        };
        bomb.defuse();
        guard
    }

    pub(crate) fn classifier(&self) -> &Classifier<T> {
        &self.classifier
    }

    /// Disarms the guard and puts the splitters back, each right after the
    /// bucket [`BucketLayout::splitter_after`] names.
    ///
    /// # Safety
    ///
    /// The `m` slots must be followed by the fully partitioned data, with
    /// bucket sizes from `bucket_starts`.
    pub(crate) unsafe fn reinsert(self, bucket_starts: &[usize]) {
        let mut this = ManuallyDrop::new(self);
        // SAFETY: `this` is never dropped, so the classifier is taken once.
        let classifier = unsafe { ManuallyDrop::take(&mut this.classifier) };
        let layout = classifier.layout();
        // SAFETY: per the contract, and the slots are the splitters' hole.
        unsafe {
            reinsert_splitters(
                this.slots,
                layout.num_splitters(),
                bucket_starts,
                classifier.into_sorted_splitters(),
                layout,
            )
        };
    }
}

impl<T> Drop for SplitterGuard<T> {
    fn drop(&mut self) {
        // SAFETY: drop runs once, and `reinsert` forgets `self`, so this is
        // the only take.
        let classifier = unsafe { ManuallyDrop::take(&mut self.classifier) };
        for (i, splitter) in classifier.into_sorted_splitters().into_iter().enumerate() {
            // SAFETY: `slots` has room for exactly the `m` splitters, and
            // those slots are uninitialized.
            unsafe { self.slots.add(i).write(splitter) };
        }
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
unsafe fn reinsert_splitters<T>(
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
