//! Element types and input distributions.
//!
//! The distributions follow the IPS4o paper (Axtmann et al., "Engineering
//! In-place (Shared-memory) Sorting Algorithms", 2020).

use std::cmp::Ordering;
use std::fmt::Write;
use std::sync::atomic::AtomicUsize;
#[cfg(feature = "cpp")]
use std::sync::atomic::Ordering::Relaxed;

use rayon::slice::ParallelSliceMut;

/// SplitMix64.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// A value in `0..n`.
    pub fn below(&mut self, n: u64) -> u64 {
        ((self.next_u64() as u128 * n as u128) >> 64) as u64
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Distribution {
    /// Uniformly random 64-bit keys.
    Uniform,
    /// Pick `i` uniformly from `0..=log2(n)`, then a key uniformly from
    /// `[2^i, 2^(i+1))`: many small keys, few large ones.
    Exponential,
    /// Sorted, then `sqrt(n)` random pairs swapped.
    AlmostSorted,
    /// `i mod floor(sqrt(n))`: about `sqrt(n)` distinct keys.
    RootDup,
    /// `(i^2 + n/2) mod n`: few distinct keys, heavily duplicated.
    TwoDup,
    /// `(i^8 + n/2) mod n`: fewer still.
    EightDup,
    Sorted,
    ReverseSorted,
    AllEqual,
}

impl Distribution {
    pub const ALL: [Distribution; 9] = [
        Distribution::Uniform,
        Distribution::Exponential,
        Distribution::AlmostSorted,
        Distribution::RootDup,
        Distribution::TwoDup,
        Distribution::EightDup,
        Distribution::Sorted,
        Distribution::ReverseSorted,
        Distribution::AllEqual,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Distribution::Uniform => "uniform",
            Distribution::Exponential => "exponential",
            Distribution::AlmostSorted => "almost_sorted",
            Distribution::RootDup => "root_dup",
            Distribution::TwoDup => "two_dup",
            Distribution::EightDup => "eight_dup",
            Distribution::Sorted => "sorted",
            Distribution::ReverseSorted => "reverse_sorted",
            Distribution::AllEqual => "all_equal",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|d| d.name() == name)
    }

    /// `n` keys from this distribution.
    pub fn keys(self, n: usize, rng: &mut Rng) -> Vec<u64> {
        let n64 = n as u64;
        let pow_mod = |i: u64, e: u32| -> u64 {
            let mut acc = 1u128;
            for _ in 0..e {
                acc = acc * i as u128 % n64.max(1) as u128;
            }
            acc as u64
        };
        match self {
            Distribution::Uniform => (0..n).map(|_| rng.next_u64()).collect(),
            Distribution::Exponential => {
                let levels = n64.max(2).ilog2() as u64 + 1;
                (0..n)
                    .map(|_| {
                        let i = rng.below(levels);
                        (1 << i) + rng.below(1 << i)
                    })
                    .collect()
            }
            Distribution::AlmostSorted => {
                let mut v: Vec<u64> = (0..n64).collect();
                let swaps = (n as f64).sqrt() as usize;
                for _ in 0..swaps {
                    let a = rng.below(n64) as usize;
                    let b = rng.below(n64) as usize;
                    v.swap(a, b);
                }
                v
            }
            Distribution::RootDup => {
                let root = ((n as f64).sqrt() as u64).max(1);
                (0..n64).map(|i| i % root).collect()
            }
            Distribution::TwoDup => (0..n64).map(|i| (pow_mod(i, 2) + n64 / 2) % n64).collect(),
            Distribution::EightDup => (0..n64).map(|i| (pow_mod(i, 8) + n64 / 2) % n64).collect(),
            Distribution::Sorted => (0..n64).collect(),
            Distribution::ReverseSorted => (0..n64).rev().collect(),
            Distribution::AllEqual => vec![42; n],
        }
    }
}

/// A sort under test.
pub struct Sorter<T> {
    pub name: &'static str,
    /// Uses [`THREADS`] threads rather than one.
    pub parallel: bool,
    pub sort: fn(&mut [T]),
}

/// Thread count for the parallel sorters, set once from `--threads`. Rayon's
/// global pool is built with the same count.
pub static THREADS: AtomicUsize = AtomicUsize::new(1);

/// An element type the runner can benchmark.
pub trait Element: Clone + 'static {
    const NAME: &'static str;
    /// Approximate heap bytes owned per element (for `--max-bytes` budgeting).
    const HEAP_BYTES: usize = 0;
    /// Builds an element whose order follows `key`.
    fn from_key(key: u64, rng: &mut Rng) -> Self;
    fn compare(a: &Self, b: &Self) -> Ordering;
    fn sorters() -> Vec<Sorter<Self>>;
}

/// Two 64-bit integers, ordered lexicographically.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pair {
    pub a: u64,
    pub b: u64,
}

/// The paper's 100-byte record: a 10-byte key compared bytewise, plus
/// payload.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Record100 {
    pub key: [u8; 10],
    pub payload: [u8; 90],
}

impl Ord for Record100 {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

impl PartialOrd for Record100 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// The Rust sorters, for a type with a total order given by `$cmp`.
macro_rules! rust_sorters {
    ($t:ty, $cmp:expr) => {{
        vec![
            Sorter::<$t> {
                name: "ips4o",
                parallel: false,
                sort: |v| ips4o::sort_unstable_by(v, $cmp),
            },
            Sorter::<$t> {
                name: "std_unstable",
                parallel: false,
                sort: |v| v.sort_unstable_by($cmp),
            },
            Sorter::<$t> {
                name: "std_stable",
                parallel: false,
                sort: |v| v.sort_by($cmp),
            },
            Sorter::<$t> {
                name: "ips4o_par",
                parallel: true,
                sort: |v| ips4o::par_sort_unstable_by(v, $cmp),
            },
            Sorter::<$t> {
                name: "rayon_par",
                parallel: true,
                sort: |v| v.par_sort_unstable_by($cmp),
            },
        ]
    }};
}

/// The C++ sorters for a type with a shim (see cpp/shim.cpp).
#[cfg(feature = "cpp")]
macro_rules! cpp_sorters {
    ($t:ty, $ips4o:ident, $std_sort:ident, $ips4o_par:ident) => {{
        unsafe extern "C" {
            fn $ips4o(data: *mut $t, len: usize);
            fn $std_sort(data: *mut $t, len: usize);
            fn $ips4o_par(data: *mut $t, len: usize, threads: i32);
        }
        vec![
            Sorter::<$t> {
                name: "cpp_ips4o",
                parallel: false,
                // SAFETY: the shim sorts exactly `len` elements in place, with
                // the same element layout and order as the Rust type.
                sort: |v| unsafe { $ips4o(v.as_mut_ptr(), v.len()) },
            },
            Sorter::<$t> {
                name: "cpp_std_sort",
                parallel: false,
                // SAFETY: as above.
                sort: |v| unsafe { $std_sort(v.as_mut_ptr(), v.len()) },
            },
            Sorter::<$t> {
                name: "cpp_ips4o_par",
                parallel: true,
                // SAFETY: as above.
                sort: |v| unsafe {
                    $ips4o_par(v.as_mut_ptr(), v.len(), THREADS.load(Relaxed) as i32)
                },
            },
        ]
    }};
}

macro_rules! all_sorters {
    ($t:ty, $cmp:expr, $ips4o:ident, $std_sort:ident, $ips4o_par:ident) => {{
        #[allow(unused_mut)]
        let mut sorters = rust_sorters!($t, $cmp);
        #[cfg(feature = "cpp")]
        sorters.extend(cpp_sorters!($t, $ips4o, $std_sort, $ips4o_par));
        sorters
    }};
}

impl Element for u64 {
    const NAME: &'static str = "u64";
    fn from_key(key: u64, _: &mut Rng) -> Self {
        key
    }
    fn compare(a: &Self, b: &Self) -> Ordering {
        a.cmp(b)
    }
    fn sorters() -> Vec<Sorter<Self>> {
        all_sorters!(
            u64,
            u64::cmp,
            cpp_ips4o_u64,
            cpp_std_sort_u64,
            cpp_ips4o_par_u64
        )
    }
}

/// Rust sorts `f64` with `total_cmp`; C++ uses `<`. The inputs contain no
/// NaNs, so the orders agree.
impl Element for f64 {
    const NAME: &'static str = "f64";
    fn from_key(key: u64, _: &mut Rng) -> Self {
        key as f64
    }
    fn compare(a: &Self, b: &Self) -> Ordering {
        a.total_cmp(b)
    }
    fn sorters() -> Vec<Sorter<Self>> {
        all_sorters!(
            f64,
            f64::total_cmp,
            cpp_ips4o_f64,
            cpp_std_sort_f64,
            cpp_ips4o_par_f64
        )
    }
}

impl Element for Pair {
    const NAME: &'static str = "pair";
    fn from_key(key: u64, rng: &mut Rng) -> Self {
        Pair {
            a: key,
            b: rng.next_u64(),
        }
    }
    fn compare(a: &Self, b: &Self) -> Ordering {
        a.cmp(b)
    }
    fn sorters() -> Vec<Sorter<Self>> {
        all_sorters!(
            Pair,
            Pair::cmp,
            cpp_ips4o_pair,
            cpp_std_sort_pair,
            cpp_ips4o_par_pair
        )
    }
}

impl Element for Record100 {
    const NAME: &'static str = "record100";
    fn from_key(key: u64, rng: &mut Rng) -> Self {
        let mut record = Record100 {
            key: [0; 10],
            payload: [0; 90],
        };
        record.key[..8].copy_from_slice(&key.to_be_bytes());
        record.key[8..].copy_from_slice(&(rng.next_u64() as u16).to_be_bytes());
        record
    }
    fn compare(a: &Self, b: &Self) -> Ordering {
        a.cmp(b)
    }
    fn sorters() -> Vec<Sorter<Self>> {
        all_sorters!(
            Record100,
            Record100::cmp,
            cpp_ips4o_record100,
            cpp_std_sort_record100,
            cpp_ips4o_par_record100
        )
    }
}

/// Fixed-width hex, so string order matches key order. Rust sorters only.
impl Element for String {
    const NAME: &'static str = "string";
    const HEAP_BYTES: usize = 16;
    fn from_key(key: u64, _: &mut Rng) -> Self {
        let mut s = String::with_capacity(16);
        write!(s, "{key:016x}").unwrap();
        s
    }
    fn compare(a: &Self, b: &Self) -> Ordering {
        a.cmp(b)
    }
    fn sorters() -> Vec<Sorter<Self>> {
        rust_sorters!(String, String::cmp)
    }
}

/// Key/value label inside a nested protobuf-like message.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtoTag {
    pub key: String,
    pub value: String,
}

/// Nested routing/identity sub-message held behind an `Option<Box<_>>`.
#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProtoEnvelope {
    pub tenant_id: u64,
    pub region: String,
    pub tags: Vec<ProtoTag>,
}

/// Inline fixed-size request metrics sub-message (128 bytes).
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtoMetrics {
    pub latency_ns: u64,
    pub bytes_in: u64,
    pub bytes_out: u64,
    pub status_code: u32,
    pub retries: u32,
    pub histogram: [u64; 12],
}

/// Deeply nested protobuf-like record (~344 bytes inline) whose ordering
/// chases `Option<Box<ProtoEnvelope>>` -> `Vec<ProtoTag>` -> `String`.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct ProtoRecord {
    pub id: u64,
    pub timestamp_ns: u64,
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub payload_hash: [u8; 32],
    pub flags: u64,
    pub metrics: ProtoMetrics,
    pub inline_payload: [u8; 128],
    pub envelope: Option<Box<ProtoEnvelope>>,
}

const _: () = {
    let size = size_of::<ProtoRecord>();
    assert!(size >= 256 && size <= 512);
};

impl Ord for ProtoRecord {
    fn cmp(&self, other: &Self) -> Ordering {
        match (&self.envelope, &other.envelope) {
            (Some(a), Some(b)) => a
                .tags
                .first()
                .map(|t| t.value.as_str())
                .cmp(&b.tags.first().map(|t| t.value.as_str())),
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Less,
            (Some(_), None) => Ordering::Greater,
        }
    }
}

impl PartialOrd for ProtoRecord {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for ProtoRecord {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for ProtoRecord {}

/// Deeply nested protobuf-like struct. Rust sorters only.
impl Element for ProtoRecord {
    const NAME: &'static str = "proto";
    // Box<ProtoEnvelope> (~64 B) + Vec<ProtoTag> (~64 B) + 3 small Strings (~96 B),
    // rounded up for allocator overhead.
    const HEAP_BYTES: usize = 256;

    fn from_key(key: u64, rng: &mut Rng) -> Self {
        let noise = rng.next_u64();
        let mut value = String::with_capacity(16);
        write!(value, "{key:016x}").unwrap();
        ProtoRecord {
            id: key,
            timestamp_ns: noise,
            trace_id: [0; 16],
            span_id: noise.to_le_bytes(),
            payload_hash: [0; 32],
            flags: noise >> 32,
            metrics: ProtoMetrics {
                latency_ns: noise & 0xffff,
                bytes_in: 1024,
                bytes_out: 256,
                status_code: 200,
                retries: 0,
                histogram: [0; 12],
            },
            inline_payload: [0; 128],
            envelope: Some(Box::new(ProtoEnvelope {
                tenant_id: noise & 0xfff,
                region: String::from("us-east1"),
                tags: vec![ProtoTag {
                    key: String::from("sort_key"),
                    value,
                }],
            })),
        }
    }

    fn compare(a: &Self, b: &Self) -> Ordering {
        a.cmp(b)
    }

    fn sorters() -> Vec<Sorter<Self>> {
        rust_sorters!(ProtoRecord, ProtoRecord::cmp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proto_record_size_in_range() {
        assert!((256..=512).contains(&size_of::<ProtoRecord>()));
    }

    #[test]
    fn proto_record_order_follows_key() {
        let mut rng = Rng::new(7);
        let keys = [0u64, 1, 42, 42, 0x00ff_ffff, u64::MAX - 1, u64::MAX];
        let records: Vec<ProtoRecord> = keys
            .iter()
            .map(|&k| ProtoRecord::from_key(k, &mut rng))
            .collect();

        for i in 0..keys.len() {
            for j in 0..keys.len() {
                assert_eq!(
                    ProtoRecord::compare(&records[i], &records[j]),
                    keys[i].cmp(&keys[j])
                );
                assert_eq!(records[i] == records[j], keys[i] == keys[j]);
            }
        }
    }

    #[test]
    fn proto_record_sorters_sort_all_distributions() {
        for dist in [
            Distribution::Uniform,
            Distribution::RootDup,
            Distribution::AllEqual,
        ] {
            let mut rng = Rng::new(123);
            let input: Vec<ProtoRecord> = dist
                .keys(256, &mut rng)
                .into_iter()
                .map(|k| ProtoRecord::from_key(k, &mut rng))
                .collect();
            for sorter in ProtoRecord::sorters() {
                let mut work = input.clone();
                (sorter.sort)(&mut work);
                assert!(
                    work.is_sorted_by(|a, b| ProtoRecord::compare(a, b).is_le()),
                    "{} failed on {}",
                    sorter.name,
                    dist.name()
                );
            }
        }
    }
}
