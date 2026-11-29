//! The one place the parallel sort spawns work.
//!
//! Normally this is rayon. Under Miri it is `std::thread::scope` instead:
//! rayon's own internals fail Miri's aliasing checks (crossbeam-epoch under
//! Stacked Borrows, rayon-core's scopes under Tree Borrows), which would
//! otherwise force those checks off for all of our parallel unsafe code.

/// Number of threads to split work across.
pub(super) fn num_threads() -> usize {
    #[cfg(not(miri))]
    return rayon::current_num_threads();
    // Enough to interleave tasks, few enough to keep Miri fast.
    #[cfg(miri)]
    return MIRI_THREADS;
}

#[cfg(miri)]
const MIRI_THREADS: usize = 4;

// Under Miri the library doesn't call rayon (the tests' thread pool is
// off too); this keeps cargo from warning that the dependency is unused.
#[cfg(miri)]
use rayon as _;

/// Calls `f` on every item, possibly in parallel, and returns once all
/// calls are done. If calls panic, every other call that started still runs
/// to completion, then one of the panics is resumed. (Calls that hadn't
/// started may never run.)
pub(super) fn for_each<I, F>(items: Vec<I>, f: F)
where
    I: Send,
    F: Fn(I) + Sync,
{
    #[cfg(not(miri))]
    {
        use rayon::prelude::*;
        items.into_par_iter().for_each(&f);
    }
    #[cfg(miri)]
    {
        use std::panic;
        use std::thread;

        let f = &f;
        let mut panics = thread::scope(|s| {
            let threads: Vec<_> = items
                .into_iter()
                .map(|item| s.spawn(move || f(item)))
                .collect();
            // Join explicitly: a scope that joins a panicked thread itself
            // panics with its own message, losing the payload.
            threads
                .into_iter()
                .filter_map(|t| t.join().err())
                .collect::<Vec<_>>()
        });
        if !panics.is_empty() {
            panic::resume_unwind(panics.swap_remove(0));
        }
    }
}
