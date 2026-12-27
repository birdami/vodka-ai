// Copyright (C) 2026 the Coroq contributors.
// SPDX-License-Identifier: GPL-3.0-or-later
// Adapted from Coroq, GPL-3.0-or-later.

use super::{LARGE, UNIT};
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering::Acquire, Ordering::Release};
use std::sync::{Arc, OnceLock, RwLock};

pub(super) const SWITCH: &str = "LARP_PIECES_READ_APART";
const PLACE: u64 = 1 << 16;
const PLACES: usize = (LARGE / PLACE) as usize;

pub(super) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::draw::opt_flag(SWITCH);
        if !on {
            tracing::info!("pieces: lookups use the shared state lock ({SWITCH}=0)");
        }
        on
    })
}

#[derive(Default)]
pub(super) struct Marks {
    written: AtomicBool,
}

impl Marks {
    pub(super) fn write(&self) {
        self.written.store(true, Release);
    }

    pub(super) fn written(&self) -> bool {
        self.written.load(Acquire)
    }
}

struct Standing {
    from: u64,
    to: u64,
    system: u64,
    marks: Arc<Marks>,
}

type Place = RwLock<Vec<Standing>>;

struct Table {
    base: u64,
    slots: Box<[OnceLock<Box<[Place]>>]>,
}

impl Table {
    fn new(base: u64, len: u64) -> Self {
        Self {
            base,
            slots: (0..len / LARGE).map(|_| OnceLock::new()).collect(),
        }
    }

    // Only writers hold STATE. Take one place at a time, and never acquire
    // STATE from a reader's callback while the place is locked.
    fn each(&self, from: u64, len: u64, mut change: impl FnMut(&mut Vec<Standing>)) {
        let Some(start) = from.checked_sub(self.base) else {
            return;
        };
        let end = (start + len.max(UNIT)).div_ceil(PLACE);
        for index in (start / PLACE) as usize..end as usize {
            let Some(slot) = self.slots.get(index / PLACES) else {
                return;
            };
            let places = slot.get_or_init(|| (0..PLACES).map(|_| Place::default()).collect());
            change(
                &mut places[index % PLACES]
                    .write()
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
    }

    fn at<T>(&self, address: u64, of: impl FnOnce(u64, &Marks) -> T) -> Option<T> {
        let index = (address.checked_sub(self.base)? / PLACE) as usize;
        let places = self.slots.get(index / PLACES)?.get()?;
        let pieces = places[index % PLACES]
            .read()
            .unwrap_or_else(|e| e.into_inner());
        // Match State::at, including holes and the padded last unit.
        let end = pieces.partition_point(|p| p.from <= address);
        let piece = pieces[..end].last()?;
        (address < piece.to).then(|| of(piece.system + (address - piece.from), &piece.marks))
    }
}

static TABLE: AtomicPtr<Table> = AtomicPtr::new(std::ptr::null_mut());

pub(super) fn opened(base: u64, len: u64) {
    if on() {
        // Opened once at startup. Isolated tests can publish a fresh range.
        TABLE.store(Box::leak(Box::new(Table::new(base, len))), Release);
    }
}

fn table() -> Option<&'static Table> {
    // SAFETY: opened only publishes leaked 'static tables with Release.
    // Every non-null pointer loaded with Acquire remains valid for 'static,
    // even if a later open replaces it.
    unsafe { TABLE.load(Acquire).as_ref() }
}

pub(super) fn stands(from: u64, len: u64, system: usize, marks: &Arc<Marks>) {
    let Some(table) = table() else { return };
    table.each(from, len, |pieces| {
        let piece = Standing {
            from,
            to: from + len.max(UNIT),
            system: system as u64,
            marks: marks.clone(),
        };
        match pieces.binary_search_by_key(&from, |p| p.from) {
            Ok(i) => pieces[i] = piece,
            Err(i) => pieces.insert(i, piece),
        }
    });
}

pub(super) fn leaves(from: u64, len: u64) {
    let Some(table) = table() else { return };
    table.each(from, len, |pieces| {
        if let Ok(i) = pieces.binary_search_by_key(&from, |p| p.from) {
            pieces.remove(i);
        }
    });
}

pub(super) fn at<T>(address: u64, of: impl FnOnce(u64, &Marks) -> T) -> Option<T> {
    table()?.at(address, of)
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::*;
    use super::{PLACE, SWITCH, at, on, table};
    use crate::descriptor::stage::run_isolated_with;
    use std::sync::mpsc;
    use std::time::Duration;

    const BASE: u64 = 0x5000_0000_0000;
    const SYSTEM: usize = 0x7000_0000_0000;
    const OTHER: usize = 0x24680;

    pub(in crate::pieces) fn chance() -> impl FnMut(u64) -> u64 {
        let mut last = 0x9E37_79B9_7F4A_7C15_u64;
        move |most| {
            last ^= last << 13;
            last ^= last >> 7;
            last ^= last << 17;
            last % most
        }
    }

    fn isolated(test: &str, value: Option<&str>) -> bool {
        run_isolated_with(test, |cmd| {
            cmd.env("LARP_HOLD_FREED", "0");
            if let Some(value) = value {
                cmd.env(SWITCH, value);
            } else {
                cmd.env_remove(SWITCH);
            }
        })
    }

    #[test]
    fn reopening_publishes_an_empty_table() {
        if isolated(
            "pieces::apart::tests::reopening_publishes_an_empty_table",
            None,
        ) {
            return;
        }
        assert!(table().is_none());
        let other = BASE + 4 * LARGE;
        for base in [BASE, other, BASE] {
            open(base as usize, (2 * LARGE) as usize);
            let current = table().unwrap();
            assert!(current.slots.iter().all(|slot| slot.get().is_none()));
            assert_eq!(at(base + 5, |system, _| system), None);
            let mut s = State::default();
            tests::insert(&mut s, base, SYSTEM, 1000);
            assert_eq!(system(base + 5), Some(SYSTEM as u64 + 5));
            assert!(current.slots[1].get().is_none());
            for outside in [base - 1, base + 2 * LARGE] {
                assert_eq!(at(outside, |system, _| system), None);
            }
            s.release(base);
            assert_eq!(system(base + 5), None);
        }
    }

    #[test]
    fn places_match_state_through_insertions_and_removals() {
        if isolated(
            "pieces::apart::tests::places_match_state_through_insertions_and_removals",
            None,
        ) {
            return;
        }
        open(BASE as usize, (2 * LARGE) as usize);
        let mut s = State::default();
        let mut chance = chance();
        let mut live = Vec::new();
        let mut hits = 0;
        for id in 1..=10_000 {
            let len = match chance(8) {
                0 => (1 << 20) + chance(5 << 20),
                1 | 2 => 1,
                _ => 1 + chance(150_000),
            }
            .next_multiple_of(UNIT);
            let from = BASE + chance((2 * LARGE - len) / UNIT) * UNIT;
            let free = s
                .pieces
                .range(..from + len)
                .next_back()
                .is_none_or(|(&a, p)| a + p.len <= from);
            if free && live.len() < 400 && chance(5) < 3 {
                tests::insert(&mut s, from, SYSTEM + id * 0x100_0000, len as usize);
                live.push((from, len));
            } else if !live.is_empty() {
                let (old, _) = live.swap_remove(chance(live.len() as u64) as usize);
                s.release(old);
            }
            let (a, n) = live
                .get(chance(1 + live.len() as u64) as usize)
                .copied()
                .unwrap_or((from, len));
            for address in [
                a - 1,
                a,
                a + n / 2,
                a + n - 1,
                a + n,
                from,
                BASE + chance(2 * LARGE),
            ] {
                let expected = s
                    .at(address)
                    .map(|(start, p)| (p.system as u64 + (address - start), Arc::as_ptr(&p.marks)));
                assert_eq!(
                    at(address, |system, marks| (system, std::ptr::from_ref(marks))),
                    expected
                );
                hits += usize::from(expected.is_some());
            }
        }
        assert!((20_000..60_000).contains(&hits));
        for (address, _) in live {
            s.release(address);
        }
        let mut places = table()
            .unwrap()
            .slots
            .iter()
            .filter_map(OnceLock::get)
            .flatten();
        assert!(places.all(|place| place.read().unwrap().is_empty()));
    }

    // In this isolated process the pager only publishes an address range.
    // It reads the pool budget at open, but no pages are handed out.
    fn open_arena() {
        extern "system" fn noop(_: usize) {}
        static COUNTERS: [AtomicU64; 14] = [const { AtomicU64::new(0) }; 14];
        let counter = |i: usize| COUNTERS[i].as_ptr() as usize;
        crate::pager::install(
            crate::pager::Title {
                lock: 0,
                lock_fn: noop as *const () as usize,
                unlock_fn: noop as *const () as usize,
                used: counter(0),
                budget: counter(1),
                starved: counter(2),
                peak: counter(3),
                categories: counter(4),
            },
            |_, _| false,
            None,
        );
        crate::pager::open(SYSTEM, 3 * crate::pager::PAGE);
    }

    fn check_lifecycle(enabled: bool) {
        open(BASE as usize, (2 * LARGE) as usize);
        assert_eq!(on(), enabled);
        assert_eq!(table().is_some(), enabled);
        open_arena();
        assert_eq!(alias_source(OTHER, 64), None);
        let address = BASE + LARGE - UNIT;
        let object = address as usize;
        let len = 2 * PLACE + UNIT;
        let insert = || {
            tests::insert(
                state().get_or_insert_with(new_state),
                address,
                SYSTEM,
                len as usize,
            );
        };
        insert();
        ended(OTHER, SYSTEM);
        assert_eq!(alias_source(OTHER, 64), None);
        state()
            .as_mut()
            .unwrap()
            .pieces
            .get_mut(&address)
            .unwrap()
            .ready = false;
        assert_eq!(alias_source(object, len + 1), None);
        state()
            .as_mut()
            .unwrap()
            .pieces
            .get_mut(&address)
            .unwrap()
            .queued(None);
        assert_eq!(alias_source(object, len), Some(address));
        assert_eq!(alias_source(object, len + 1), Some(address));
        for offset in [0, UNIT, UNIT + PLACE, len - 1] {
            assert_eq!(system(address + offset), Some(SYSTEM as u64 + offset));
        }
        assert_eq!(system(address + len), None);
        assert_eq!(
            readable_unwritten(address, 4, Reader::Constants),
            Some(SYSTEM as u64)
        );
        gpu_written(address + len - 1, 1);
        assert_eq!(readable_unwritten(address, 4, Reader::Constants), None);
        assert_eq!(readable(address + 8, 4, Reader::Header), SYSTEM as u64 + 8);
        assert!(state().as_ref().unwrap().pieces[&address].marks.written());
        gpu_written(address + len, 4);
        assert_eq!(make(object, 0, 0x1000, 64, 1), None);
        assert_eq!(system(address + len - 1), None);
        assert_eq!(readable(address, 4, Reader::Header), address);
        assert_eq!(
            readable_unwritten(address, 4, Reader::Constants),
            Some(address)
        );
        #[cfg(feature = "diagnostics")]
        {
            let count = |i: usize| FRAME[i].load(Relaxed);
            assert_eq!((count(ALIAS_NO_PIECE), count(ALIAS_PAST_END)), (2, 1));
            assert_eq!((count(ENDED_NO_PIECE), count(REMADE)), (1, 1));
            assert_eq!(
                (count(WRITES), count(WRITE_BYTES), count(WRITES_NO_PIECE)),
                (1, 1, 1)
            );
            assert_eq!(WRITE_BINDS.lock().unwrap().get(&0), Some(&1));
            assert_eq!(count(READS_WRITTEN + Reader::Header as usize), 1);
            assert_eq!(count(READS + Reader::Constants as usize), 1);
            assert_eq!(count(READ_NO_PIECE), 2);
        }
        for retire in 0..4 {
            insert();
            assert_eq!(
                readable_unwritten(address, 4, Reader::Constants),
                Some(SYSTEM as u64)
            );
            match retire {
                0 => ended(object, SYSTEM),
                1 => unmade(address),
                2 => released(SYSTEM, 1),
                _ => assert_eq!(initial_address(&STATE, address, address, false), None),
            }
            assert!(!objects::may_have_one(object));
            assert_eq!(alias_source(object, 1), None);
            assert_eq!(system(address), None);
            assert_eq!(system(address + len - 1), None);
        }
    }

    #[test]
    fn lifecycle_by_place() {
        if !isolated("pieces::apart::tests::lifecycle_by_place", None) {
            check_lifecycle(true);
        }
    }

    #[test]
    fn lifecycle_with_the_switch_off() {
        if !isolated(
            "pieces::apart::tests::lifecycle_with_the_switch_off",
            Some("0"),
        ) {
            check_lifecycle(false);
        }
    }

    #[test]
    fn stable_pieces_survive_concurrent_changes_to_their_neighbours() {
        if isolated(
            "pieces::apart::tests::stable_pieces_survive_concurrent_changes_to_their_neighbours",
            None,
        ) {
            return;
        }
        open(BASE as usize, LARGE as usize);
        let mut s = State::default();
        for i in (0..64).step_by(2) {
            tests::insert(&mut s, BASE + i * UNIT, SYSTEM + i as usize * 4096, 1);
        }
        let start = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for reader in 0..3 {
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for n in 0..40_000 {
                        let i = (n + reader) % 64;
                        let address = BASE + i * UNIT + 5;
                        let got = readable(address, 4, Reader::Header);
                        assert!(
                            got == SYSTEM as u64 + i * 4096 + 5 || (i % 2 == 1 && got == address)
                        );
                    }
                });
            }
            start.wait();
            for _ in 0..200 {
                for i in (1..64).step_by(2) {
                    tests::insert(&mut s, BASE + i * UNIT, SYSTEM + i as usize * 4096, 1);
                }
                for i in (1..64).step_by(2) {
                    s.release(BASE + i * UNIT);
                }
            }
        });
    }

    #[test]
    fn objects_published_on_one_thread_are_retired_on_another() {
        if isolated(
            "pieces::apart::tests::objects_published_on_one_thread_are_retired_on_another",
            None,
        ) {
            return;
        }
        open(BASE as usize, LARGE as usize);
        let (made, to_end) = mpsc::sync_channel::<usize>(32);
        std::thread::scope(|scope| {
            scope.spawn(move || {
                for id in 0..10_000 {
                    let address = BASE + (id % 1024) * UNIT;
                    tests::insert(state().get_or_insert_with(new_state), address, SYSTEM, 1);
                    made.send(address as usize).unwrap();
                }
            });
            scope.spawn(move || {
                for object in to_end {
                    ended(object, SYSTEM);
                }
            });
        });
        let g = state();
        let s = g.as_ref().unwrap();
        assert!(s.pieces.is_empty() && s.by_object.is_empty());
        assert_eq!(s.resting.len(), 10_000);
    }

    #[test]
    fn readers_and_absent_objects_do_not_wait_for_state() {
        if isolated(
            "pieces::apart::tests::readers_and_absent_objects_do_not_wait_for_state",
            None,
        ) {
            return;
        }
        open(BASE as usize, LARGE as usize);
        let mut loading = state();
        tests::insert(loading.get_or_insert_with(new_state), BASE, SYSTEM, 512);
        let (send, receive) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                ended(OTHER, 0x1000);
                assert_eq!(make(OTHER, 0, 0x1000, 64, 1), None);
                assert_eq!(alias_source(OTHER, 64), None);
                assert_eq!(system(BASE + 5), Some(SYSTEM as u64 + 5));
                assert_eq!(readable(BASE + 100, 4, Reader::Header), SYSTEM as u64 + 100);
                assert_eq!(
                    readable_unwritten(BASE, 4, Reader::Constants),
                    Some(SYSTEM as u64)
                );
                #[cfg(not(feature = "diagnostics"))]
                {
                    gpu_written(BASE + 4, 8);
                    assert_eq!(readable_unwritten(BASE, 4, Reader::Constants), None);
                }
                send.send(()).unwrap();
            });
            let completed = receive.recv_timeout(Duration::from_secs(3));
            drop(loading);
            completed.expect("the recording thread waited for STATE");
        });
    }
}
