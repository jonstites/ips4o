//! The shared test suite, run against the reference, sequential and parallel
//! sorts under each test configuration, plus differential tests against the
//! reference.

use std::cmp::Ordering;
use std::mem;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicU64, AtomicUsize};

use crate::config::{Config, DefaultConfig, base_case_size, block_size};
#[cfg(feature = "parallel")]
use crate::parallel;
use crate::test_util::*;
use crate::util::Rng;
use crate::{partition, reference, sequential};

/// A sort implementation under test. Comparators are `Fn + Sync` and
/// elements `Send + Sync`, so the same tests drive the parallel sort.
trait Sorter {
    /// Whether the input still holds every element after a comparator panic.
    /// The reference sort consumes its `Vec`, so it drops them instead.
    const KEEPS_ELEMENTS_ON_PANIC: bool;

    /// Input lengths to test under config `C`.
    fn lengths<C: Config>() -> Vec<usize> {
        lengths()
    }

    fn sort<T, F, C>(v: &mut Vec<T>, compare: &F, seed: u64)
    where
        T: Send + Sync,
        F: Fn(&T, &T) -> Ordering + Sync,
        C: Config;
}

struct Reference;
impl Sorter for Reference {
    const KEEPS_ELEMENTS_ON_PANIC: bool = false;

    fn sort<T, F, C>(v: &mut Vec<T>, compare: &F, seed: u64)
    where
        T: Send + Sync,
        F: Fn(&T, &T) -> Ordering + Sync,
        C: Config,
    {
        *v = reference::sort_with_config::<T, _, C>(mem::take(v), &mut |a, b| compare(a, b), seed);
    }
}

struct Sequential;
impl Sorter for Sequential {
    const KEEPS_ELEMENTS_ON_PANIC: bool = true;

    fn sort<T, F, C>(v: &mut Vec<T>, compare: &F, seed: u64)
    where
        T: Send + Sync,
        F: Fn(&T, &T) -> Ordering + Sync,
        C: Config,
    {
        sequential::sort::<T, _, C>(v, &mut |a, b| compare(a, b), seed);
    }
}

/// The parallel sort on a 4-thread pool, so several stripes really run at
/// once (the tiny configs make even small inputs partition in parallel).
#[cfg(feature = "parallel")]
struct Parallel;
#[cfg(feature = "parallel")]
impl Sorter for Parallel {
    const KEEPS_ELEMENTS_ON_PANIC: bool = true;

    /// Under Miri, every thread runs on one simulated core and each test
    /// takes about half a minute, so test fewer lengths, and none for
    /// configs that wouldn't partition in parallel at those lengths anyway
    /// (the default config needs `2 * 2^16` elements).
    fn lengths<C: Config>() -> Vec<usize> {
        if !cfg!(miri) {
            lengths()
        } else if 2 * C::PAR_MIN_STRIPE > 64 {
            Vec::new()
        } else {
            vec![0, 1, 2, 3, 5, 8, 13, 21, 34, 64]
        }
    }

    fn sort<T, F, C>(v: &mut Vec<T>, compare: &F, seed: u64)
    where
        T: Send + Sync,
        F: Fn(&T, &T) -> Ordering + Sync,
        C: Config,
    {
        on_four_threads(|| parallel::sort::<T, F, C>(v, compare, seed));
    }
}

/// Runs `op` with 4 threads available to the parallel sort. Under Miri, the
/// parallel sort uses scoped threads instead of rayon, reporting 4 threads for
/// stripe counts while spawning a scoped thread per task.
#[cfg(feature = "parallel")]
fn on_four_threads<R: Send>(op: impl FnOnce() -> R + Send) -> R {
    #[cfg(not(miri))]
    {
        use std::sync::OnceLock;

        static POOL: OnceLock<rayon::ThreadPool> = OnceLock::new();
        let pool = POOL.get_or_init(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .unwrap()
        });
        pool.install(op)
    }
    #[cfg(miri)]
    op()
}

fn by_key(a: &Tracked, b: &Tracked) -> Ordering {
    a.key.cmp(&b.key)
}

fn sorts_patterns<S: Sorter, C: Config>() {
    for n in S::lengths::<C>() {
        for (name, input) in patterns(n, n as u64) {
            let mut expected = input.clone();
            expected.sort_unstable();
            let mut v = input;
            S::sort::<_, _, C>(&mut v, &u64::cmp, n as u64);
            assert_eq!(v, expected, "pattern {name}, n={n}");
        }
    }
}

fn sorts_tracked_with_duplicates<S: Sorter, C: Config>() {
    for n in S::lengths::<C>() {
        for modulus in [1, 2, 3, 10, 1000] {
            let drops = DropCounter::new();
            let keys: Vec<u64> = random_keys(n, n as u64)
                .into_iter()
                .map(|k| k % modulus)
                .collect();
            let mut v = tracked(&keys, &drops);
            S::sort::<_, _, C>(&mut v, &by_key, n as u64);
            assert_sorted_permutation(&v, &keys);
            drop(v);
            assert_eq!(drops.get(), n, "n={n} modulus={modulus}");
        }
    }
}

/// The comparator mutates elements through `&T` (frees a `Box` held in a
/// `Mutex`). If the sort ever compared against a bitwise copy of an element
/// while the original was still live, this would double-free, and Miri would
/// catch it.
fn survives_interior_mutation<S: Sorter, C: Config>() {
    for n in S::lengths::<C>() {
        let drops = DropCounter::new();
        let keys = random_keys(n, n as u64 ^ 0xabc);
        let mut v = tracked(&keys, &drops);
        let evil = |a: &Tracked, b: &Tracked| {
            drop(a.scratch.lock().unwrap().take());
            *b.scratch.lock().unwrap() = Some(Box::new(b.key));
            by_key(a, b)
        };
        S::sort::<_, _, C>(&mut v, &evil, n as u64);
        assert_sorted_permutation(&v, &keys);
        drop(v);
        assert_eq!(drops.get(), n);
    }
}

/// Panics at various points, including in the middle of local
/// classification. The in-place sort must leave a full permutation behind.
fn comparator_panics<S: Sorter, C: Config>() {
    for n in S::lengths::<C>().into_iter().filter(|&n| n > 0).step_by(7) {
        let keys = random_keys(n, n as u64 ^ 0x5eed);
        for panic_at in [0, 1, n / 3, n / 2, n, 2 * n, 3 * n] {
            let drops = DropCounter::new();
            let mut v = tracked(&keys, &drops);
            let calls = AtomicUsize::new(0);
            let compare = |a: &Tracked, b: &Tracked| {
                if calls.fetch_add(1, SeqCst) == panic_at {
                    test_panic();
                }
                by_key(a, b)
            };
            let result = catch_test_panic(|| S::sort::<_, _, C>(&mut v, &compare, n as u64));
            match result {
                // Not enough comparisons happened to hit `panic_at`.
                Ok(()) => assert_sorted_permutation(&v, &keys),
                Err(()) if S::KEEPS_ELEMENTS_ON_PANIC => assert_permutation(&v, n),
                Err(()) => {}
            }
            drop(v);
            assert_eq!(drops.get(), n, "n={n} panic_at={panic_at}");
        }
    }
}

/// A comparator that is not an order at all. std's sort may panic on this
/// (it is allowed to), and so may we. Either way, no element may be lost or
/// duplicated.
fn garbage_comparator<S: Sorter, C: Config>() {
    for n in S::lengths::<C>().into_iter().step_by(3) {
        let keys = random_keys(n, n as u64);
        let drops = DropCounter::new();
        let mut v = tracked(&keys, &drops);
        let calls = AtomicU64::new(n as u64);
        let orderings = [Ordering::Less, Ordering::Equal, Ordering::Greater];
        let garbage =
            |_: &Tracked, _: &Tracked| orderings[Rng::new(calls.fetch_add(1, SeqCst)).below(3)];
        let result = catch_any_panic(|| S::sort::<_, _, C>(&mut v, &garbage, n as u64));
        if result.is_ok() || S::KEEPS_ELEMENTS_ON_PANIC {
            assert_permutation(&v, n);
        }
        drop(v);
        assert_eq!(drops.get(), n);
    }
}

/// Equality buckets should finish all-equal input in one partitioning pass:
/// about (L + 1) comparisons per element, plus the sample. Without them, the
/// input sinks into one bucket at every level.
fn all_equal_input_is_linear<S: Sorter>() {
    let n = 50_000;
    let comparisons = AtomicUsize::new(0);
    let compare = |a: &u64, b: &u64| {
        comparisons.fetch_add(1, SeqCst);
        a.cmp(b)
    };
    let mut v = vec![7u64; n];
    S::sort::<_, _, DefaultConfig>(&mut v, &compare, 0);
    assert_eq!(v.len(), n);
    let comparisons = comparisons.into_inner();
    assert!(
        comparisons < 12 * n,
        "{comparisons} comparisons for {n} equal elements"
    );
}

/// Sorted, reverse-sorted and all-equal input take one pass (at most
/// `n - 1` comparisons, plus one to pick the direction).
fn presorted_input_is_linear<S: Sorter>() {
    let n = 10_000u64;
    let inputs = [
        (0..n).collect::<Vec<_>>(),
        (0..n).rev().collect(),
        vec![7; n as usize],
    ];
    for input in inputs {
        let comparisons = AtomicU64::new(0);
        let compare = |a: &u64, b: &u64| {
            comparisons.fetch_add(1, SeqCst);
            a.cmp(b)
        };
        let mut v = input;
        S::sort::<_, _, DefaultConfig>(&mut v, &compare, 0);
        assert!(v.is_sorted());
        let comparisons = comparisons.into_inner();
        assert!(comparisons <= n, "{comparisons} comparisons");
    }
}

fn large_inputs<S: Sorter>() {
    for n in [10_000, 100_000, 1 << 20] {
        for (name, input) in patterns(n, 42) {
            let mut expected = input.clone();
            expected.sort_unstable();
            let mut v = input;
            S::sort::<_, _, DefaultConfig>(&mut v, &u64::cmp, n as u64);
            assert_eq!(v, expected, "pattern {name}, n={n}");
        }
    }
}

fn zero_sized_types_never_call_the_comparator<S: Sorter>() {
    let mut v = vec![(); 1000];
    S::sort::<_, _, DefaultConfig>(&mut v, &|_: &(), _: &()| panic!("called"), 0);
    assert_eq!(v.len(), 1000);
}

/// With the same seed, every implementation picks the same splitters, so
/// one partitioning step must produce the same buckets as the reference:
/// same sizes, same elements (in any order within a bucket), same splitters
/// in between. `partition` runs one step of the implementation under test.
fn same_partition_as_reference<S: Sorter, C: Config>(
    partition: impl Fn(&mut [u64], &mut Rng) -> partition::Partition,
) {
    for n in S::lengths::<C>()
        .into_iter()
        .filter(|&n| n > base_case_size::<u64, C>())
    {
        for (name, input) in patterns(n, n as u64) {
            let seed = n as u64 ^ 0xd1ff;
            let expected =
                reference::partition::<_, _, C>(input.clone(), &mut u64::cmp, &mut Rng::new(seed));
            let mut v = input;
            let got = partition(&mut v, &mut Rng::new(seed));

            if let Err(e) = expected.check(&v, &got) {
                panic!("pattern {name}, n={n}: {e}");
            }
        }
    }
}

fn sequential_partition_matches_reference<C: Config>() {
    same_partition_as_reference::<Sequential, C>(|v, rng| {
        let mut scratch = partition::Scratch::new(block_size::<u64, C>());
        sequential::partition::<_, _, C>(v, &mut u64::cmp, rng, &mut scratch)
    });
}

/// The parallel step, with 2 to 5 stripes (as many as the input allows).
#[cfg(feature = "parallel")]
fn parallel_partition_matches_reference<C: Config>() {
    for stripes in 2..=5 {
        same_partition_as_reference::<Parallel, C>(|v, rng| {
            on_four_threads(|| {
                let scratch = parallel::ScratchPool::new(block_size::<u64, C>());
                parallel::partition::<_, _, C>(v, &u64::cmp, rng, stripes, &scratch)
            })
        });
    }
}

/// Instantiates the suite for each implementation and configuration.
macro_rules! suite {
    ($($module:ident => $config:ty,)*) => {
        mod reference_sort {
            use super::*;
            $(mod $module {
                use super::*;
                #[test] #[cfg_attr(miri, ignore = "safe code: nothing for Miri to check")] fn patterns() { sorts_patterns::<Reference, $config>() }
                #[test] #[cfg_attr(miri, ignore = "safe code: nothing for Miri to check")] fn tracked_with_duplicates() { sorts_tracked_with_duplicates::<Reference, $config>() }
                #[test] #[cfg_attr(miri, ignore = "safe code: nothing for Miri to check")] fn interior_mutation() { survives_interior_mutation::<Reference, $config>() }
                #[test] #[cfg_attr(miri, ignore = "safe code: nothing for Miri to check")] fn panics() { comparator_panics::<Reference, $config>() }
                #[test] #[cfg_attr(miri, ignore = "safe code: nothing for Miri to check")] fn garbage() { garbage_comparator::<Reference, $config>() }
            })*
        }
        mod sequential_sort {
            use super::*;
            $(mod $module {
                use super::*;
                #[test] fn patterns() { sorts_patterns::<Sequential, $config>() }
                #[test] fn tracked_with_duplicates() { sorts_tracked_with_duplicates::<Sequential, $config>() }
                #[test] fn interior_mutation() { survives_interior_mutation::<Sequential, $config>() }
                #[test] fn panics() { comparator_panics::<Sequential, $config>() }
                #[test] fn garbage() { garbage_comparator::<Sequential, $config>() }
                #[test] fn same_partition_as_reference() { sequential_partition_matches_reference::<$config>() }
            })*
        }
        #[cfg(feature = "parallel")]
        mod parallel_sort {
            use super::*;
            $(mod $module {
                use super::*;
                #[test] fn patterns() { sorts_patterns::<Parallel, $config>() }
                #[test] fn tracked_with_duplicates() { sorts_tracked_with_duplicates::<Parallel, $config>() }
                #[test] fn interior_mutation() { survives_interior_mutation::<Parallel, $config>() }
                #[test] fn panics() { comparator_panics::<Parallel, $config>() }
                #[test] fn garbage() { garbage_comparator::<Parallel, $config>() }
                #[test] fn same_partition_as_reference() { parallel_partition_matches_reference::<$config>() }
            })*
        }
    };
}

suite! {
    two_buckets => TwoBuckets,
    four_buckets => FourBuckets,
    eight_buckets => EightBuckets,
    default_config => DefaultConfig,
}

macro_rules! per_impl {
    ($($(#[$meta:meta])* $name:ident => $sorter:ty,)*) => {$(
        $(#[$meta])*
        mod $name {
            use super::*;
            #[test]
            #[cfg_attr(miri, ignore = "too slow under Miri")]
            fn all_equal_linear() { all_equal_input_is_linear::<$sorter>() }
            #[test]
            #[cfg_attr(miri, ignore = "too slow under Miri")]
            fn large() { large_inputs::<$sorter>() }
            #[test]
            fn zero_sized() { zero_sized_types_never_call_the_comparator::<$sorter>() }
        }
    )*};
}

per_impl! {
    reference_only => Reference,
    sequential_only => Sequential,
    #[cfg(feature = "parallel")]
    parallel_only => Parallel,
}

// The reference sort has no presorted check.
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn sequential_presorted_linear() {
    presorted_input_is_linear::<Sequential>();
}

#[cfg(feature = "parallel")]
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn parallel_presorted_linear() {
    presorted_input_is_linear::<Parallel>();
}

/// The parallel presorted check, with tasks spanning several pieces (tiny
/// stripes, so all 4 threads get a task): presorted input comes out sorted,
/// and a single out-of-order pair is found wherever it falls.
#[cfg(feature = "parallel")]
#[test]
#[cfg_attr(miri, ignore = "safe code: nothing for Miri to check")]
fn parallel_presorted_check() {
    on_four_threads(|| {
        for n in [5000u64, 5001] {
            let sorted: Vec<u64> = (0..n).map(|x| x / 3).collect();
            let reversed: Vec<u64> = sorted.iter().rev().copied().collect();
            for (input, descending) in [(&sorted, false), (&reversed, true)] {
                let mut v = input.clone();
                assert!(parallel::sort_if_presorted::<_, _, TwoBuckets>(
                    &mut v,
                    &u64::cmp
                ));
                assert_eq!(v, sorted, "n={n} descending={descending}");
                for p in 0..n as usize - 1 {
                    // Put pair `(p, p + 1)` out of order, keeping the
                    // direction that the first and last elements decide.
                    let mut v = input.clone();
                    if descending {
                        v[p + 1] = v[p] + 1;
                    } else {
                        v[p] = v[p + 1] + 1;
                    }
                    let unsorted = v.clone();
                    assert!(
                        !parallel::sort_if_presorted::<_, _, TwoBuckets>(&mut v, &u64::cmp),
                        "n={n} descending={descending} p={p}"
                    );
                    assert_eq!(v, unsorted);
                }
            }
        }
    });
}

#[test]
fn public_api() {
    let mut v: Vec<i32> = (0..10_000).map(|i| (i * 7919) % 1000 - 500).collect();
    let mut expected = v.clone();
    expected.sort_unstable();
    crate::sort_unstable(&mut v);
    assert_eq!(v, expected);
    crate::sort_unstable_by(&mut v, |a, b| b.cmp(a));
    assert!(v.iter().rev().is_sorted());
    crate::sort_unstable_by_key(&mut v, |x| x.abs());
    assert!(v.windows(2).all(|w| w[0].abs() <= w[1].abs()));
}

#[cfg(feature = "parallel")]
#[test]
#[cfg_attr(miri, ignore = "too slow under Miri")]
fn public_parallel_api() {
    let mut v: Vec<i64> = (0..1_000_000)
        .map(|i| (i * 7919) % 100_003 - 50_000)
        .collect();
    let mut expected = v.clone();
    expected.sort_unstable();
    crate::par_sort_unstable(&mut v);
    assert_eq!(v, expected);
    crate::par_sort_unstable_by(&mut v, |a, b| b.cmp(a));
    assert!(v.iter().rev().is_sorted());
    crate::par_sort_unstable_by_key(&mut v, |x| x.abs());
    assert!(v.windows(2).all(|w| w[0].abs() <= w[1].abs()));
}
