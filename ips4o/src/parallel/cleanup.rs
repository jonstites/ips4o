//! Phase 5: parallel cleanup.
//!
//! The sequential cleanup (`sequential::cleanup`) handles buckets in order,
//! because each bucket's spill sits in the next bucket's head, which must
//! be emptied before the next bucket can be filled. Here that order
//! dependency is removed with two passes, each parallel over buckets:
//!
//! 1. Move every bucket's spill (fewer than `B` elements) into its slot of
//!    a scratch array. Afterwards every head is empty.
//! 2. Fill each bucket's holes ([`Placed::fill_bucket`]).
//!
//! Buckets' holes, spills and buffers are pairwise disjoint, so the tasks
//! never touch the same memory.

use std::ptr;

use super::{SendPtr, tasks};
use crate::partition::permute::Placed;
use crate::partition::{Buffers, uninit_vec};

/// Moves every bucket's remaining elements (spills, overflow block, and all
/// stripes' bucket buffers) into its holes and marks `buffers` empty.
///
/// # Safety
///
/// The state block permutation returns (`placed`), for `data` and
/// `overflow`, with `buffers` holding every stripe's bucket buffers.
pub(super) unsafe fn cleanup<T: Send>(
    data: SendPtr<T>,
    placed: &Placed<'_>,
    overflow: SendPtr<T>,
    buffers: &mut [Buffers<'_, T>],
) {
    let bs = placed.buckets.block_size();
    let num_buckets = placed.buckets.num_buckets();

    // Pass 1: spills out of the way.
    let mut spills = uninit_vec::<T>(num_buckets * bs);
    tasks::for_each(spills.chunks_mut(bs).enumerate().collect(), |(b, slot)| {
        let spill = placed.spill(b);
        // Only touch `data` if there is a spill: for the last buckets, it
        // can start past the end of `data`, and even computing a pointer
        // there is undefined behavior.
        if !spill.is_empty() {
            // SAFETY: the spill is this bucket's elements, inside `data`;
            // no other bucket's spill overlaps it. It moves into this
            // bucket's own slot (`spill.len() < bs`).
            unsafe {
                ptr::copy_nonoverlapping(
                    data.get().add(spill.start),
                    slot.as_mut_ptr().cast::<T>(),
                    spill.len(),
                )
            };
        }
    });

    // Pass 2: fill every bucket's holes.
    let spills = SendPtr(spills.as_mut_ptr().cast::<T>());
    let stripe_buffers: &[Buffers<'_, T>] = &*buffers;
    tasks::for_each((0..num_buckets).collect(), |b| {
        // SAFETY: every head is empty after pass 1. The spill slot, the
        // overflow block and the stripes' buffers hold this bucket's
        // remaining elements; different buckets use disjoint holes and
        // sources.
        unsafe {
            placed.fill_bucket(
                data.get(),
                b,
                spills.get().add(b * bs),
                overflow.get(),
                stripe_buffers.iter().map(|stripe| stripe.peek(b)),
            )
        };
    });
    for stripe in buffers {
        stripe.mark_empty();
    }
}
