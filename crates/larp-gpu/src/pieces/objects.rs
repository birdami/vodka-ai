// Copyright (C) 2026 the Coroq contributors.
// SPDX-License-Identifier: GPL-3.0-or-later
// Adapted from Coroq, GPL-3.0-or-later.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering::AcqRel, Ordering::Acquire, Ordering::Relaxed};

const BITS: u32 = 20;
static WITH_ONE: [AtomicU8; 1 << BITS] = [const { AtomicU8::new(0) }; 1 << BITS];

fn count(object: usize) -> &'static AtomicU8 {
    &WITH_ONE[((object as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (u64::BITS - BITS)) as usize]
}

// Collisions cost a lookup under STATE. Once a bucket has lost track of
// its exact count, it must keep asking STATE even after removals.
fn change(object: usize, next: impl Fn(u8) -> u8) {
    let _ = count(object).fetch_update(AcqRel, Relaxed, |n| (n < u8::MAX).then(|| next(n)));
}

#[inline]
pub(super) fn may_have_one(object: usize) -> bool {
    count(object).load(Acquire) != 0
}

#[derive(Default)]
pub(super) struct Objects(HashMap<usize, u64>);

impl Objects {
    pub(super) fn piece_of(&self, object: usize) -> Option<u64> {
        self.0.get(&object).copied()
    }

    pub(super) fn has(&mut self, object: usize, piece: u64) {
        if self.0.insert(object, piece).is_none() {
            change(object, |n| n + 1);
        }
    }

    pub(super) fn loses(&mut self, object: usize, piece: u64) {
        if self.piece_of(object) == Some(piece) {
            self.0.remove(&object);
            change(object, |n| n.saturating_sub(1));
        }
    }
}

// Allow the existing state tests to inspect the index without exposing mutation.
#[cfg(test)]
impl std::ops::Deref for Objects {
    type Target = HashMap<usize, u64>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::descriptor::stage::run_isolated;
    use crate::pieces::apart::tests::chance;

    #[test]
    fn the_filter_tracks_live_objects_through_churn() {
        if run_isolated("pieces::objects::tests::the_filter_tracks_live_objects_through_churn") {
            return;
        }
        let mut chance = chance();
        let (mut objects, mut held) = (Objects::default(), HashMap::new());
        let mut order: Vec<usize> = Vec::new();
        let (mut without, mut taken_for_one) = (0, 0);
        for piece in 1..300_000_u64 {
            let object = 0x1_4000_0000 + chance(1 << 22) as usize * 0x40;
            if order.len() < 60_000 || chance(2) == 0 {
                objects.has(object, piece);
                if held.insert(object, piece).is_none() {
                    order.push(object);
                }
            } else {
                let object = order.swap_remove(chance(order.len() as u64) as usize);
                let piece = held.remove(&object).expect("it has one");
                objects.loses(object, piece + 1);
                assert_eq!(
                    objects.piece_of(object),
                    Some(piece),
                    "another piece than its own changes nothing"
                );
                objects.loses(object, piece);
                objects.loses(object, piece);
                assert_eq!(objects.piece_of(object), None);
            }
            let near = order[chance(order.len() as u64) as usize];
            for object in [
                object,
                near,
                0x1_4000_0000 + chance(1 << 22) as usize * 0x40,
            ] {
                let piece = held.get(&object).copied();
                assert_eq!(objects.piece_of(object), piece);
                assert!(
                    may_have_one(object) || piece.is_none(),
                    "{object:#x} has a piece"
                );
                without += u64::from(piece.is_none());
                taken_for_one += u64::from(piece.is_none() && may_have_one(object));
            }
        }
        assert!(
            held.len() > 50_000 && without > 100_000,
            "{} objects, {without} without",
            held.len()
        );
        assert!(
            taken_for_one * 10 < without,
            "{taken_for_one} of the {without} without a piece still take the lock"
        );
        for (object, piece) in held {
            objects.loses(object, piece);
        }
        assert!(
            WITH_ONE.iter().all(|n| n.load(Relaxed) == 0),
            "nothing stays behind"
        );
    }

    #[test]
    fn saturated_buckets_never_rule_out_a_live_object() {
        if run_isolated("pieces::objects::tests::saturated_buckets_never_rule_out_a_live_object") {
            return;
        }
        // The inverse of the hash multiplier gives distinct objects whose
        // products all have the same high bits.
        let object = |i: u64| i.wrapping_mul(0xF1DE_83E1_9937_733D) as usize;
        let mut objects = Objects::default();
        objects.has(object(1), 10);
        objects.has(object(1), 11);
        objects.loses(object(1), 10);
        assert_eq!(objects.piece_of(object(1)), Some(11));
        assert_eq!(count(object(1)).load(Relaxed), 1);
        for i in 2..=256 {
            objects.has(object(i), i);
        }
        assert_eq!(count(object(1)).load(Relaxed), u8::MAX);
        for i in 2..=256 {
            objects.loses(object(i), i);
            assert!(may_have_one(object(1)));
        }
        objects.loses(object(1), 11);
        assert_eq!(count(object(1)).load(Relaxed), u8::MAX);
    }
}
