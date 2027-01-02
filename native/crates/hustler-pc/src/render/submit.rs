// VODKA Continued, 2026-12-29. Adapt skuza-oss's async compute setting (fb9c548d, 6d08b4de).
// https://git.gtahub.st/ClemEsBot1/vodka-continued/commit/fb9c548d3625c119561780e0c21ef8f8f5184d88
// https://git.gtahub.st/ClemEsBot1/vodka-continued/commit/6d08b4deb60ee48fc2fb248d65d1a0fea0d3e803
// VODKA Continued, 2026-12-27. Native rendering and settings integration for PR #340. See native/NOTICE.md for credits.
// VODKA Continued, 2026-12-26. Register waits with the fence lookup and guard late memory polling.
// VODKA Continued, 2026-12-26. Reuse an outstanding fence notification across late-word timeouts.
// VODKA Continued, 2026-12-30. Retain ray build scratch through the lists that use it.
//! Our lists on the card's queues, in the engine's order (`docs/PC_RENDER.md`, "Submission").
//!
//! The engine takes lists, closes them, publishes them in batches, and a thread of its own gives those to its queues. It still does, but the
//! lists and queues it has are ours ([`super::objects`]). A list of the engine's is no more than an order: which lists of ours run, which
//! word it waits for, which it writes behind that ([`Order`]). Its five queues are five of the card's, and each gets that order as it is.
//! (With one of the card's for the four that only have dispatches a frame took as long; and what waits there for a word that is written later
//! has to be held back here, for a queue that waits does nothing else.)
//!
//! **Words.** The engine's queues wait for each other with words in memory whose values only rise. On the card each is a fence
//! ([`Signals`]): the write is a signal, the wait a wait, and either may come first. The memory follows when the card has come that far,
//! which a thread sees to ([`Submission::work`]): the engine's processor looks at some, and at the words of the batches.
//!
//! A list and its memory are used again when the card is through with their batch. What was used last is used next, so that few are in use. To begin
//! them anew takes the driver up to half a millisecond after a long list, so a thread of its own does it ahead ([`Submission::make_ready`]).
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, INFINITE, SetEvent, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_HIGHEST, WaitForMultipleObjects, WaitOnAddress,
    WakeByAddressAll,
};
use windows::core::Interface;

use super::clock;
use super::fast::Map;
use super::files::word;
use super::labels;
use super::mapper::Mapper;
use super::objects;
use super::recorder::{Assets, Lists, Open};
use super::slow::{self, On};
use crate::d3d::err;

/// The engine's queues: the one for graphics, four for dispatches alone.
pub(crate) const QUEUES: usize = 5;
/// How often words are looked at that no signal of a batch tells of (milliseconds).
const LOOK: u32 = 1;

/// How long [`Submission::still`] waits for the card, and for lists that are not sent yet: another thread may be about to.
const THROUGH: Duration = Duration::from_millis(500);
const UNSENT: Duration = Duration::from_millis(20);

pub(super) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// One thing the engine's list has its queue do.
pub(crate) enum Order {
    /// Run a list of ours.
    Run(Open),
    Late(Open, Record),
    /// Go on when the word there is at least so much.
    Wait { address: u64, value: u64 },
    /// Write it when all before is done. Others may wait for it.
    Write { address: u64, value: u64 },
    /// The same for a word nobody waits for: it may be late.
    Note { address: u64, value: u32 },
}

pub(crate) type Record = Box<dyn FnOnce(&ID3D12GraphicsCommandList7) + Send>;

/// The most a thread sleeps on a word before it looks again by itself (milliseconds): should nobody wake it, that costs a moment and not the game.
const ASLEEP: u32 = 25;

/// How the engine's threads waited for words of ours: over at once, soon, by our call, by the time ([`ASLEEP`]); how long they slept in all.
static WAITS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static SLEPT: AtomicU64 = AtomicU64::new(0);

/// A word of ours that the engine's processor looks at: how far a queue is.
#[repr(C, align(64))]
#[derive(Default)]
pub(crate) struct Word {
    value: AtomicU64,
    /// Events that somebody wants to be set, and from what value on.
    events: Mutex<Vec<(u64, usize)>>,
}

impl Word {
    pub(crate) fn address(&self) -> u64 {
        self.value.as_ptr() as u64
    }

    pub(crate) fn now(&self) -> u64 {
        self.value.load(Acquire)
    }

    pub(crate) fn reached(&self, value: u64) {
        self.value.store(value, Release);
        // Threads sleep on the word until it changes ([`Word::wait`]): Windows tells them, not the store.
        // SAFETY: an address is all this is: nothing is read there.
        unsafe { WakeByAddressAll(self.value.as_ptr().cast()) };
        lock(&self.events).retain(|&(from, event)| from > value || !set(event));
    }

    /// The calling thread sleeps until the word is at least `value`, compared as the engine does it: 56 bits, which may begin anew.
    pub(crate) fn wait(&self, value: u64) {
        let there = |now: u64| now.wrapping_sub(value) & 1 << 55 == 0;
        let over = |how: usize| {
            WAITS[how].fetch_add(1, Relaxed);
        };
        if there(self.now()) {
            return over(0);
        }
        // (Going to sleep and being woken takes longer than what is left of many of these waits.)
        for _ in 0..64 {
            std::hint::spin_loop();
            if there(self.now()) {
                return over(1);
            }
        }
        let since = Instant::now();
        let mut late = false;
        loop {
            let now = self.now();
            if there(now) {
                break;
            }
            // SAFETY: the word, and what it was, for as long as the call takes. (It comes back at once if that is not what is there any more.)
            late = unsafe { WaitOnAddress(self.value.as_ptr().cast(), (&raw const now).cast(), 8, Some(ASLEEP)) }.is_err();
        }
        let waited = since.elapsed().as_micros() as u64;
        SLEPT.fetch_add(waited, Relaxed);
        super::reflex::nvapi::waited(waited);
        slow::spent(On::Card, since.elapsed());
        over(if late { 3 } else { 2 });
    }

    /// `event` is set as soon as the word is at least `value`.
    pub(crate) fn tell(&self, value: u64, event: usize) {
        let mut events = lock(&self.events);
        // (Under the lock: what is reached meanwhile finds it there.)
        if self.now() >= value {
            set(event);
        } else {
            events.push((value, event));
        }
    }
}

/// Sets an event of the engine's. `true`: it is done with.
fn set(event: usize) -> bool {
    // SAFETY: an event the engine gave us for this.
    let _ = unsafe { SetEvent(HANDLE(event as *mut _)) };
    true
}

/// A list and the memory its commands are in.
struct Pair {
    // Keep the list's scratch buffers, descriptors and pipelines through its fence.
    assets: Option<Assets>,
    scene: Option<Arc<super::framegen::Copies>>,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList7,
    /// Pre-cast base interface to avoid COM QueryInterface on every submission.
    cmd_list: ID3D12CommandList,
    kind: usize,
    /// It is begun, and the card is not through with it; and whether it was sent to a queue.
    begun: bool,
    sent: bool,
    since: Instant,
}

/// Kept from recording through the fence of the batch that actually ran it.
struct Ran {
    _heap: Option<Arc<super::views::Visible>>,
    pair: usize,
    raw: Option<Box<super::dlss::raw::Flight>>,
    marks: Vec<u64>,
    compactions: Option<Arc<super::rays::Compactions>>,
    _sharpen: Option<Arc<super::sharpen::Flight>>,
}

/// What goes out with the next call, and what is told of with the next signal.
#[derive(Default)]
struct Going {
    group: Vec<Option<ID3D12CommandList>>,
    scene: Option<(usize, Box<super::framegen::Inputs>)>,
    ran: Vec<Ran>,
    notes: Vec<(u64, u32)>,
    signalled: u64,
}

/// What happens when a queue has come to signal `n`.
struct Landing {
    n: u64,
    /// The pairs that are free again, and what was in them ([`Open::marks`]).
    ran: Vec<Ran>,
    notes: Vec<(u64, u32)>,
    word: Arc<Word>,
    value: u64,
}

/// One of the card's queues.
struct Card {
    queue: ID3D12CommandQueue,
    kind: usize,
    done: ID3D12Fence,
    going: Mutex<Going>,
    landing: Mutex<VecDeque<Landing>>,
}

/// Since the start.
#[derive(Default)]
pub(crate) struct Counts {
    ran: [AtomicU64; QUEUES],
    calls: [AtomicU64; QUEUES],
    signals: AtomicU64,
    /// Lists that never ran: the engine's began anew or was none of ours, or they are of the wrong kind for the queue.
    stale: AtomicU64,
    nowhere: AtomicU64,
    wrong: AtomicU64,
    /// Time in the queues' `ExecuteCommandLists`.
    microseconds: AtomicU64,
    /// The longest time from a list's beginning until the card was through with it, in microseconds, since the last line. (What lists use is given
    /// back some frames after its last use: they have to be through by then.)
    longest: AtomicU64,
    /// Lists that were begun anew when somebody wanted one, not ahead of that, and the microseconds that took.
    unready: AtomicU64,
    waited: AtomicU64,
}

/// Whether `LARP_ASYNC_COMPUTE` turns async compute off. The engine is asked by the same words (`crate::engine::threads`).
pub(crate) fn async_compute_off(setting: Option<&str>) -> bool {
    matches!(setting.map(str::trim), Some("0" | "off" | "false" | "no" | "OFF" | "FALSE" | "NO"))
}

// Queue and list types must agree for the life of a Submission. Off still keeps
// four separate dispatch queues and their own fences in Native.
fn command_types(setting: Option<&str>) -> [D3D12_COMMAND_LIST_TYPE; 2] {
    let dispatch = if async_compute_off(setting) { D3D12_COMMAND_LIST_TYPE_DIRECT } else { D3D12_COMMAND_LIST_TYPE_COMPUTE };
    [D3D12_COMMAND_LIST_TYPE_DIRECT, dispatch]
}

/// See the module.
pub(crate) struct Submission {
    command_types: [D3D12_COMMAND_LIST_TYPE; 2],
    device: ID3D12Device1,
    /// Who puts memory behind addresses our lists use: the queues wait for it.
    mapper: Arc<Mapper>,
    pairs: Mutex<Vec<Pair>>,
    /// Pairs nobody uses, by kind: as the card left them, and begun anew.
    free: [Mutex<Vec<usize>>; 2],
    ready: [Mutex<Vec<usize>>; 2],
    /// Whether there are more of the first kind since [`Self::make_ready`] looked.
    more: (Mutex<bool>, Condvar),
    cards: [Card; QUEUES],
    /// Auto-reset event dedicated to `SetEventOnMultipleFenceCompletion` on queue fences.
    queue_wake: Event,
    signals: Signals,
    pub(crate) counts: Counts,
}

/// Return code from `WaitForMultipleObjects(&[queue_wake, signals.wake], ...)` when `signals.wake` fired.
const WAIT_LATE: WAIT_EVENT = WAIT_EVENT(WAIT_OBJECT_0.0 + 1);

/// Scratch buffers reused across `Submission::land_with` calls on the worker thread.
#[derive(Default)]
struct LandScratch {
    completed: Vec<Landing>,
    freed: [Vec<usize>; 2],
    drop_assets: Vec<Assets>,
    drop_scenes: Vec<Arc<super::framegen::Copies>>,
}

/// A late word or `by_card` write can wake `signals.wake` or time out while the five queues
/// stand still. Neither consumes `queue_wake`, and this worker is its only waiter, so keep the
/// `SetEventOnMultipleFenceCompletion` registration in both cases. Only a `queue_wake` hit
/// (`WAIT_OBJECT_0`) or an error clears `pending`.
fn wait_for_queues(
    pending: &mut Option<[u64; QUEUES]>,
    done: [u64; QUEUES],
    arm: impl FnOnce([u64; QUEUES]) -> bool,
    late: impl FnOnce() -> bool,
    wait: impl FnOnce(u32) -> WAIT_EVENT,
) {
    let reuse = pending.as_ref() == Some(&done);
    let armed = reuse || arm(done.map(|d| d + 1));
    let limit = if armed && !late() { INFINITE } else { LOOK };
    let result = wait(limit);
    let keep = armed && (result == WAIT_TIMEOUT || result == WAIT_LATE);
    if !keep {
        *pending = None;
    } else if !reuse {
        *pending = Some(done);
    }
}

impl Submission {
    /// `graphics`: the card's queue that runs the engine's graphics queue. Those for its compute queues are made here.
    pub(crate) fn new(device: &ID3D12Device, graphics: ID3D12CommandQueue, mapper: Arc<Mapper>) -> Result<Submission, String> {
        let card = |queue: ID3D12CommandQueue, kind| -> Result<Card, String> {
            // SAFETY: a plain creation.
            let done = unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.map_err(err("a fence for our lists"))?;
            Ok(Card { queue, kind, done, going: Mutex::default(), landing: Mutex::default() })
        };
        let command_types = command_types(std::env::var("LARP_ASYNC_COMPUTE").ok().as_deref());
        let compute = || {
            let desc = D3D12_COMMAND_QUEUE_DESC { Type: command_types[1], ..Default::default() };
            // SAFETY: a plain creation.
            card(unsafe { device.CreateCommandQueue(&desc) }.map_err(err("a queue for dispatches"))?, 1)
        };
        // SAFETY: a plain creation.
        let queue_wake = Event(unsafe { CreateEventW(None, false, false, None) }.map_err(err("an event for our queues"))?);
        Ok(Submission {
            command_types,
            cards: [card(graphics, 0)?, compute()?, compute()?, compute()?, compute()?],
            device: device.cast().map_err(err("a device that waits for several fences"))?,
            mapper,
            pairs: Mutex::default(),
            free: Default::default(),
            ready: Default::default(),
            more: Default::default(),
            queue_wake,
            signals: Signals::new(device)?,
            counts: Counts::default(),
        })
    }

    /// The card's queue for one of the engine's.
    pub(crate) fn queue(&self, which: usize) -> &ID3D12CommandQueue {
        &self.cards[which].queue
    }

    /// For a game that stands still: how far each of the card's queues is, and the words between them. (Whoever stands still may have a lock.)
    pub(crate) fn standing(&self) -> String {
        let queue = |(n, c): (usize, &Card)| {
            // SAFETY: a plain query.
            let at = unsafe { c.done.GetCompletedValue() };
            match c.going.try_lock() {
                Ok(g) => format!("queue {n}: at {at} of {} ends, {} lists not sent", g.signalled, g.group.len()),
                Err(_) => format!("queue {n}: at {at}, and somebody is at it"),
            }
        };
        let queues: Vec<_> = self.cards.iter().enumerate().map(queue).collect();
        format!("{}; {}", queues.join("; "), self.signals.standing())
    }

    /// The engine's queue `which` is given a list with this in it. (It may stay here until [`Self::sent`].)
    pub(crate) fn go(&self, which: usize, orders: Vec<Order>) {
        let card = &self.cards[which];
        let mut g = lock(&card.going);
        for order in orders {
            let order = match order {
                Order::Late(open, record) => {
                    self.flush(which, &mut g);
                    record(&open.list);
                    if unsafe { open.list.Close() }.is_err() {
                        self.lost(open, &self.counts.wrong);
                        continue;
                    }
                    Order::Run(open)
                }
                order => order,
            };
            match order {
                Order::Late(..) => unreachable!(),
                Order::Run(mut open) => {
                    let (assets, raw) = match open.assets.take() {
                        Some(Assets::Raw(work, bench)) => (bench.map(Assets::Bench), Some(work)),
                        held => (held, None),
                    };
                    let (kind, cmd_list) = {
                        let pair = &mut lock(&self.pairs)[open.number];
                        pair.sent = true;
                        pair.assets = assets;
                        (pair.kind, pair.cmd_list.clone())
                    };
                    if kind == card.kind {
                        if let Some(mut inputs) = open.scene {
                            // Only the last scene is presented. Earlier copies are
                            // still written by the GPU and need their own leases.
                            if let Some((pair, earlier)) = g.scene.take() {
                                inputs.said.reset |= earlier.said.reset;
                                lock(&self.pairs)[pair].scene = Some(earlier.copies);
                            }
                            g.scene = Some((open.number, inputs));
                        }
                        super::listing::ran(open.name, which);
                        labels::went("run", which, open.name, 0);
                        g.group.push(Some(cmd_list));
                        g.ran.push(Ran { _heap: open.heap, pair: open.number, raw, marks: open.marks, compactions: open.compactions, _sharpen: open.sharpen });
                        self.counts.ran[which].fetch_add(1, Relaxed);
                    } else {
                        self.lost(open, &self.counts.wrong);
                    }
                }
                Order::Wait { address, value } => {
                    labels::went("waits", which, address, value);
                    self.signals.wait_or_flush(address, value, || {
                        self.flush(which, &mut g);
                        &card.queue
                    });
                }
                Order::Write { address, value } => {
                    self.flush(which, &mut g);
                    labels::went("writes", which, address, value);
                    self.signals.write(&card.queue, address, value);
                }
                Order::Note { address, value } => g.notes.push((address, value)),
            }
        }
    }

    /// That was all of a call of the engine's: it goes out.
    pub(crate) fn sent(&self, which: usize) {
        self.flush(which, &mut lock(&self.cards[which].going));
    }

    fn flush(&self, which: usize, g: &mut Going) {
        if g.group.is_empty() {
            return;
        }
        let queue = &self.cards[which].queue;
        let began = Instant::now();
        // (If that fails the device is gone, and the next call says it.)
        let _ = self.mapper.before(queue);
        // SAFETY: closed lists of the queue's kind, which nobody records into before the card is through with them.
        unsafe { queue.ExecuteCommandLists(&g.group) };
        // A concurrent present can take the copies as soon as we publish them.
        // Queue their writers first, keeping the producer lease until its fence.
        if let Some((pair, inputs)) = g.scene.take() {
            lock(&self.pairs)[pair].scene = Some(super::framegen::went(*inputs));
        }
        // A closed or discarded list proves nothing. Mark only the suffix
        // passed to this ExecuteCommandLists, on the queue that received it.
        if crate::settings::raw_armed() {
            let first = g.ran.len() - g.group.len();
            for ran in &g.ran[first..] {
                if let Some(raw) = &ran.raw {
                    raw.submitted(which);
                }
            }
        }
        labels::went("called", which, began.elapsed().as_micros() as u64, g.group.len() as u64);
        g.group.clear();
        self.counts.calls[which].fetch_add(1, Relaxed);
        self.counts.microseconds.fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        slow::spent(On::Lists, began.elapsed());
    }

    /// The engine wants `word` to say `value` when its queue has come so far: the end of a batch.
    pub(crate) fn signal(&self, which: usize, word: &Arc<Word>, value: u64) {
        let card = &self.cards[which];
        let mut g = lock(&card.going);
        self.flush(which, &mut g);
        g.signalled += 1;
        let n = g.signalled;
        labels::went("ends", which, word.address(), value);
        let (ran, notes) = (std::mem::take(&mut g.ran), std::mem::take(&mut g.notes));
        lock(&card.landing).push_back(Landing { n, ran, notes, word: word.clone(), value });
        self.counts.signals.fetch_add(1, Relaxed);
        // SAFETY: the queue's own fence. (If it fails the device is gone, and the next call says it.)
        let _ = unsafe { card.queue.Signal(&card.done, n) };
    }

    /// The engine's processor wrote a word that a queue may wait for.
    pub(crate) fn told(&self, address: u64, value: u64) {
        labels::went("told", 0, address, value);
        self.signals.told(address, value);
    }

    /// Does what waited for the card, as far as it has come. How far that is.
    #[cfg(test)]
    pub(crate) fn land(&self) -> [u64; QUEUES] {
        self.land_with(&mut LandScratch::default())
    }

    fn land_with(&self, scratch: &mut LandScratch) -> [u64; QUEUES] {
        // SAFETY: plain queries. (A device that is gone says all ones: nothing of it matters any more.)
        let done = std::array::from_fn(|which| unsafe { self.cards[which].done.GetCompletedValue() });
        // (Behind that: a batch that is through finds the words it wrote in memory before its own is.)
        self.signals.look();
        scratch.freed[0].clear();
        scratch.freed[1].clear();
        for (card, &done) in self.cards.iter().zip(&done) {
            scratch.completed.clear();
            {
                let mut landing = lock(&card.landing);
                while landing.front().is_some_and(|l| l.n <= done) {
                    scratch.completed.push(landing.pop_front().expect("just seen"));
                }
            }
            if scratch.completed.is_empty() {
                continue;
            }
            let any_ran = scratch.completed.iter().any(|l| !l.ran.is_empty());
            if any_ran {
                // Detach held scene/upscaler references first while keeping `begun = true`,
                // then drop them and run completion hooks unlocked before `still()`/`through()`
                // can observe the pairs as idle.
                scratch.drop_scenes.clear();
                scratch.drop_assets.clear();
                {
                    let mut pairs = lock(&self.pairs);
                    for l in &scratch.completed {
                        for Ran { pair, .. } in &l.ran {
                            let p = &mut pairs[*pair];
                            if let Some(s) = p.scene.take() {
                                scratch.drop_scenes.push(s);
                            }
                            if let Some(held) = p.assets.take() {
                                scratch.drop_assets.push(held);
                            }
                        }
                    }
                }
                scratch.drop_scenes.clear();
                scratch.drop_assets.clear();
                let clock = clock::there();
                for l in &mut scratch.completed {
                    for Ran { pair, marks, raw, compactions, .. } in &mut l.ran {
                        // Release arena ranges before waking the engine for this batch.
                        *compactions = None;
                        if done != u64::MAX
                            && let Some(work) = raw
                        {
                            work.complete();
                        }
                        if let Some(clock) = clock {
                            clock.landed(card.kind, *pair, marks);
                        }
                    }
                }
                let mut max_us = 0u64;
                {
                    let mut pairs = lock(&self.pairs);
                    for l in &scratch.completed {
                        for Ran { pair, .. } in &l.ran {
                            let p = &mut pairs[*pair];
                            (p.begun, p.sent) = (false, false);
                            max_us = max_us.max(p.since.elapsed().as_micros() as u64);
                            scratch.freed[p.kind].push(*pair);
                        }
                    }
                }
                if max_us != 0 {
                    self.counts.longest.fetch_max(max_us, Relaxed);
                }
            }
            for l in &scratch.completed {
                for &(address, value) in &l.notes {
                    if word(address & !7).is_some() {
                        // SAFETY: memory of the title's, which its card's queue was told to write.
                        unsafe { AtomicU32::from_ptr(address as *mut u32) }.store(value, Release);
                    }
                }
                labels::went("through", card.kind, l.word.address(), l.value);
                l.word.reached(l.value);
            }
        }
        scratch.completed.clear();
        let mut woke = false;
        for (kind, batch) in scratch.freed.iter_mut().enumerate() {
            if !batch.is_empty() {
                lock(&self.free[kind]).extend(batch.drain(..));
                woke = true;
            }
        }
        if woke {
            *lock(&self.more.0) = true;
            self.more.1.notify_one();
        }
        done
    }

    /// Follows the queues until the process ends.
    pub(crate) fn work(&self) {
        // SAFETY: this thread's own. (The engine's threads wait for what it writes.)
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
        let fences: [Option<ID3D12Fence>; QUEUES] = std::array::from_fn(|which| Some(self.cards[which].done.clone()));
        let wakes = [self.queue_wake.0, self.signals.wake.0];
        let mut scratch = LandScratch::default();
        let mut pending = None;
        let mut gone = false;
        loop {
            let done = self.land_with(&mut scratch);
            if done.contains(&u64::MAX) {
                pending = None;
                if !std::mem::replace(&mut gone, true) {
                    tracing::error!("PC renderer: the card's device is gone: nothing that was sent to it comes back");
                }
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            wait_for_queues(
                &mut pending,
                done,
                // SAFETY: one target per fence. The fences and `queue_wake` live as long as self.
                |next| unsafe {
                    self.device
                        .SetEventOnMultipleFenceCompletion(
                            fences.as_ptr(),
                            next.as_ptr(),
                            QUEUES as u32,
                            D3D12_MULTIPLE_FENCE_WAIT_FLAG_ANY,
                            self.queue_wake.0,
                        )
                        .is_ok()
                },
                || self.signals.any_poll_late(),
                // SAFETY: both event handles live as long as self.
                |limit| unsafe { WaitForMultipleObjects(&wakes, false, limit) },
            );
        }
    }

    /// Skip background cleanup if a list is still open or the pairs are busy.
    pub(super) fn idle(&self) -> bool {
        self.pairs.try_lock().is_ok_and(|pairs| pairs.iter().all(|p| !p.begun))
    }

    /// Whether the card is through with every list that was begun before `when`, and none of those is still being written.
    pub(crate) fn through(&self, when: Instant) -> bool {
        lock(&self.pairs).iter().all(|p| !p.begun || p.since > when)
    }

    fn give_back(&self, pair: usize) {
        let (kind, scene, assets) = {
            let pair = &mut lock(&self.pairs)[pair];
            let scene = pair.scene.take();
            (pair.begun, pair.sent) = (false, false);
            self.counts.longest.fetch_max(pair.since.elapsed().as_micros() as u64, Relaxed);
            (pair.kind, scene, pair.assets.take())
        };
        drop(scene);
        drop(assets);
        lock(&self.free[kind]).push(pair);
        *lock(&self.more.0) = true;
        self.more.1.notify_one();
    }

    /// Begins a pair anew that nobody uses.
    fn anew(&self, number: usize) -> Result<(), String> {
        let (allocator, list) = {
            let p = &lock(&self.pairs)[number];
            (p.allocator.clone(), p.list.clone())
        };
        // SAFETY: the card is through with them, and nobody else has them.
        unsafe {
            allocator.Reset().map_err(err("a list's memory again"))?;
            list.Reset(&allocator, None).map_err(err("a list again"))
        }
    }

    /// Begins those anew that are not, so far. `false`: the device is gone.
    pub(crate) fn all_ready(&self) -> bool {
        for (free, ready) in self.free.iter().zip(&self.ready) {
            loop {
                let Some(number) = lock(free).pop() else { break };
                if self.anew(number).is_err() {
                    // (Whoever wants one says what is wrong.)
                    lock(free).push(number);
                    return false;
                }
                lock(ready).push(number);
            }
        }
        true
    }

    /// Begins lists anew as soon as the card is through with them, until the process ends.
    pub(crate) fn make_ready(&self) {
        // SAFETY: this thread's own.
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
        while self.all_ready() {
            let mut more = lock(&self.more.0);
            while !std::mem::take(&mut *more) {
                more = self.more.1.wait(more).unwrap_or_else(|e| e.into_inner());
            }
        }
    }

    /// A list of ours that will not run.
    fn lost(&self, open: Open, how: &AtomicU64) {
        how.fetch_add(1, Relaxed);
        self.give_back(open.number);
    }

    /// What the engine's list had in it when it began anew.
    pub(crate) fn forgotten(&self, orders: Vec<Order>) {
        for order in orders {
            match order {
                Order::Run(open) => self.lost(open, &self.counts.stale),
                Order::Late(open, _) => {
                    let _ = unsafe { open.list.Close() };
                    self.lost(open, &self.counts.stale);
                }
                _ => {}
            }
        }
    }

    pub(crate) fn line(&self) -> String {
        let c = &self.counts;
        let n = |v: &AtomicU64| v.load(Relaxed);
        let all = |v: &[AtomicU64]| v.iter().map(|v| n(v).to_string()).collect::<Vec<_>>().join("+");
        let (open, oldest) = lock(&self.pairs).iter().filter(|p| p.begun).fold((0, Duration::ZERO), |(n, o), p| (n + 1, o.max(p.since.elapsed())));
        format!(
            "lists: {} run in {} calls, on the graphics queue and the four compute queues; {:.1} ms in those calls; {} signals; {} lists made, {} begun anew only \
             when wanted, {:.1} ms; the card was \
             through with one {} ms after its beginning at the latest since the last line, {open} are begun now, the oldest {} ms ago; {} \
             never ran because the engine's list began anew, {} had none to run in, {} of the wrong kind; {}; the engine's threads waited for a queue {} times \
             (over at once + soon + woken + not woken), {:.0} ms asleep in all",
            all(&c.ran),
            all(&c.calls),
            n(&c.microseconds) as f64 / 1000.0,
            n(&c.signals),
            lock(&self.pairs).len(),
            n(&c.unready),
            n(&c.waited) as f64 / 1000.0,
            c.longest.swap(0, Relaxed) / 1000,
            oldest.as_millis(),
            n(&c.stale),
            n(&c.nowhere),
            n(&c.wrong),
            self.signals.line(),
            all(&WAITS),
            n(&SLEPT) as f64 / 1000.0,
        )
    }
}

impl Lists for Submission {
    fn through(&self, when: Instant) -> bool {
        Submission::through(self, when)
    }

    fn open(&self, compute: bool) -> Result<Open, String> {
        let kind = usize::from(compute);
        let ready = lock(&self.ready[kind]).pop();
        let number = match ready {
            Some(number) => Some(number),
            None => {
                let number = lock(&self.free[kind]).pop();
                if let Some(number) = number {
                    let began = Instant::now();
                    self.anew(number)?;
                    self.counts.unready.fetch_add(1, Relaxed);
                    self.counts.waited.fetch_add(began.elapsed().as_micros() as u64, Relaxed);
                }
                number
            }
        };
        if let Some(number) = number {
            let p = &mut lock(&self.pairs)[number];
            (p.begun, p.since) = (true, Instant::now());
            return Ok(Open { heap: None, list: p.list.clone(), number, name: 0, beside: compute, marks: Vec::new(), crumbs: Vec::new(), scene: None, assets: None, compactions: None, sharpen: None });
        }
        let kind_of = self.command_types[kind];
        // SAFETY: plain creations.
        let (allocator, list, cmd_list) = unsafe {
            let allocator: ID3D12CommandAllocator = self.device.CreateCommandAllocator(kind_of).map_err(err("memory for a list"))?;
            let list: ID3D12GraphicsCommandList = self.device.CreateCommandList(0, kind_of, &allocator, None).map_err(err("a list"))?;
            let list7 = list.cast::<ID3D12GraphicsCommandList7>().map_err(err("a list that knows barriers"))?;
            let cmd_list = list7.cast::<ID3D12CommandList>().map_err(err("a command list"))?;
            (allocator, list7, cmd_list)
        };
        let mut pairs = lock(&self.pairs);
        pairs.push(Pair { scene: None, assets: None, allocator, list: list.clone(), cmd_list, kind, begun: true, sent: false, since: Instant::now() });
        Ok(Open { heap: None, list, number: pairs.len() - 1, name: 0, beside: compute, marks: Vec::new(), crumbs: Vec::new(), scene: None, assets: None, compactions: None, sharpen: None })
    }

    fn send(&self, open: Open, token: usize) {
        // SAFETY: the list a context of the engine's has open.
        match unsafe { objects::List::at(token) } {
            Some(list) => list.put(Order::Run(open)),
            None => self.lost(open, &self.counts.nowhere),
        }
    }

    fn waste(&self, open: Open) {
        self.give_back(open.number);
    }

    fn still(&self, f: &mut dyn FnMut()) -> Result<(), [usize; 2]> {
        let began = Instant::now();
        loop {
            {
                // (Whoever begins a list needs these.)
                let pairs = lock(&self.pairs);
                let sent = pairs.iter().filter(|p| p.begun && p.sent).count();
                let unsent = pairs.iter().filter(|p| p.begun).count() - sent;
                if unsent + sent == 0 {
                    f();
                    return Ok(());
                }
                if began.elapsed() >= if unsent != 0 { UNSENT } else { THROUGH } {
                    return Err([unsent, sent]);
                }
            }
            // (The thread that follows the queues gives them back.)
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}

/// An event, given back in the end.
struct Event(HANDLE);

// SAFETY: a handle of the process, for any of its threads.
unsafe impl Send for Event {}
// SAFETY: as above.
unsafe impl Sync for Event {}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: ours.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// A word of the engine's, as the card has it.
struct Signal {
    fence: ID3D12Fence,
    /// Whether somebody signals the fence as the word is written: a queue, or [`Signals::told`].
    followed: bool,
    last: u64,
    /// The last value a queue was told to wait for.
    asked: u64,
}

enum FenceUse {
    Wait(u64),
    Write(u64),
}

/// A word and its fence that do not say the same yet.
struct Late {
    address: u64,
    value: u64,
    fence: ID3D12Fence,
    /// The card writes it: the memory follows the fence. Else a queue waits for one that nobody was seen to write: the fence follows the memory.
    by_card: bool,
    /// Whether this entry needs periodic polling (CPU-written word without a known writer, or `SetEventOnCompletion` fallback).
    poll: bool,
}

/// The words the engine's queues wait for each other with, by address.
struct Signals {
    device: ID3D12Device,
    all: Mutex<Map<u64, Signal>>,
    late: Mutex<Vec<Late>>,
    /// Number of words with a writer. The table never removes a word, so this cannot wrap.
    first_writers: AtomicU64,
    any: AtomicBool,
    /// True only when at least one `Late` entry requires periodic polling (CPU-written word without a known writer, or fence event fallback).
    poll_late: AtomicBool,
    wake: Event,
    waits: AtomicU64,
    writes: AtomicU64,
    told: AtomicU64,
    /// Waits for words nobody was seen to write; writes of less than was there; words whose memory was gone.
    strange: AtomicU64,
    fell: AtomicU64,
    gone: AtomicU64,
}

impl Signals {
    fn new(device: &ID3D12Device) -> Result<Signals, String> {
        // SAFETY: a plain creation.
        let wake = Event(unsafe { CreateEventW(None, false, false, None) }.map_err(err("an event for our lists"))?);
        Ok(Signals {
            device: device.clone(),
            all: Mutex::default(),
            late: Mutex::default(),
            first_writers: AtomicU64::new(0),
            any: AtomicBool::new(false),
            poll_late: AtomicBool::new(false),
            wake,
            waits: AtomicU64::new(0),
            writes: AtomicU64::new(0),
            told: AtomicU64::new(0),
            strange: AtomicU64::new(0),
            fell: AtomicU64::new(0),
            gone: AtomicU64::new(0),
        })
    }

    /// Record the wait or write while looking up the fence. The flag says whether a writer follows the word.
    fn fence(&self, address: u64, use_of: FenceUse) -> Option<(ID3D12Fence, bool)> {
        let mut all = lock(&self.all);
        let s = match all.entry(address) {
            std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::hash_map::Entry::Vacant(e) => {
                // SAFETY: a plain creation. (If it fails the device is gone, and the next call says it.)
                let fence = unsafe { self.device.CreateFence(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
                e.insert(Signal { fence, followed: false, last: 0, asked: 0 })
            }
        };
        match use_of {
            FenceUse::Wait(value) => s.asked = value,
            FenceUse::Write(value) => {
                if value < s.last {
                    self.fell.fetch_add(1, Relaxed);
                }
                s.last = value;
                if !std::mem::replace(&mut s.followed, true) {
                    // Nothing may set the fence to what memory said before the first writer took over.
                    let mut late = lock(&self.late);
                    self.first_writers.fetch_add(1, Relaxed);
                    late.retain(|l| l.by_card || l.address != address);
                    self.poll_late.store(late.iter().any(|l| l.poll), Release);
                }
            }
        }
        Some((s.fence.clone(), s.followed))
    }

    fn write(&self, queue: &ID3D12CommandQueue, address: u64, value: u64) {
        self.writes.fetch_add(1, Relaxed);
        let Some((fence, _)) = self.fence(address, FenceUse::Write(value)) else { return };
        // SAFETY: a fence that lives as long as `self`.
        let _ = unsafe { queue.Signal(&fence, value) };
        self.is_late(address, value, fence, None);
    }

    fn wait_or_flush<'a>(&self, address: u64, value: u64, flush: impl FnOnce() -> &'a ID3D12CommandQueue) {
        self.waits.fetch_add(1, Relaxed);
        let before = self.first_writers.load(Relaxed);
        let Some((fence, followed)) = self.fence(address, FenceUse::Wait(value)) else { return };
        // SAFETY: a plain query on a live fence.
        let done = unsafe { fence.GetCompletedValue() };
        if followed && done >= value && done != u64::MAX {
            return;
        }
        let queue = flush();
        // SAFETY: the queue waits on a live fence even when a writer already signals it.
        let _ = unsafe { queue.Wait(&fence, value) };
        // SAFETY: only a word without a known writer needs a completion check for polling.
        if !followed && unsafe { fence.GetCompletedValue() } < value {
            self.strange.fetch_add(1, Relaxed);
            self.is_late(address, value, fence, Some(before));
        }
    }

    fn told(&self, address: u64, value: u64) {
        self.told.fetch_add(1, Relaxed);
        let Some((fence, _)) = self.fence(address, FenceUse::Write(value)) else { return };
        // SAFETY: as above.
        let _ = unsafe { fence.Signal(value) };
    }

    /// Only memory polls carry a count of first writers from before the wait.
    fn is_late(&self, address: u64, value: u64, fence: ID3D12Fence, before: Option<u64>) {
        let mut late = lock(&self.late);
        // First writers change the count under both locks. The late lock orders the comparison
        // with their cleanup. A writer that comes later will remove the poll itself.
        if before.is_some_and(|n| n != self.first_writers.load(Relaxed)) {
            // A writer appeared during the wait. Recheck this word in the writer's lock order.
            drop(late);
            let all = lock(&self.all);
            if all.get(&address).is_none_or(|s| s.followed) {
                return;
            }
            late = lock(&self.late);
        }
        let by_card = before.is_none();
        // Publish `Late` and `self.any = true` before arming `SetEventOnCompletion` outside `self.late`,
        // so `look()` sees the entry immediately without holding the mutex across the D3D12 call.
        late.push(Late { address, value, fence: fence.clone(), by_card, poll: !by_card });
        self.any.store(true, Release);
        if !by_card {
            self.poll_late.store(true, Release);
        }
        drop(late);
        if by_card {
            // SAFETY: live fence and live `signals.wake` handle owned by `self`.
            if unsafe { fence.SetEventOnCompletion(value, self.wake.0) }.is_err() {
                let mut late = lock(&self.late);
                let mut still_present = false;
                for l in late.iter_mut() {
                    if l.by_card && l.address == address && l.value == value {
                        l.poll = true;
                        still_present = true;
                    }
                }
                if still_present {
                    self.poll_late.store(true, Release);
                }
                drop(late);
                if still_present {
                    // SAFETY: ours.
                    let _ = unsafe { SetEvent(self.wake.0) };
                }
            }
        } else {
            // SAFETY: ours.
            let _ = unsafe { SetEvent(self.wake.0) };
        }
    }

    #[cfg(test)]
    fn any_late(&self) -> bool {
        self.any.load(Acquire)
    }

    fn any_poll_late(&self) -> bool {
        self.poll_late.load(Acquire)
    }

    /// Lets memory and fences say the same.
    fn look(&self) {
        if !self.any.load(Acquire) {
            return;
        }
        let mut late = lock(&self.late);
        let mut need_poll = false;
        late.retain(|l| {
            // SAFETY: a plain query.
            if l.by_card && unsafe { l.fence.GetCompletedValue() } < l.value {
                need_poll |= l.poll;
                return true;
            }
            let Some(now) = word(l.address) else {
                self.gone.fetch_add(1, Relaxed);
                return false;
            };
            if l.by_card {
                // SAFETY: memory of the title's with a word its queues use, which is there.
                unsafe { AtomicU64::from_ptr(l.address as *mut u64) }.store(l.value, Release);
                labels::went("in memory", 0, l.address, l.value);
                return false;
            }
            if now >= l.value {
                // SAFETY: nobody else signals it (see [`Self::fence`], which takes this lock).
                let _ = unsafe { l.fence.Signal(now) };
            }
            let keep = now < l.value;
            need_poll |= keep;
            keep
        });
        self.any.store(!late.is_empty(), Release);
        self.poll_late.store(need_poll, Release);
    }

    /// The words, as they are now.
    fn standing(&self) -> String {
        let Ok(all) = self.all.try_lock() else { return "somebody has the words between the queues".into() };
        let one = |(address, s): (&u64, &Signal)| {
            // SAFETY: a plain query.
            let at = unsafe { s.fence.GetCompletedValue() };
            format!("the word at {address:#x}: a queue waits for {}, {} was written last{}, the card has it at {at}, memory says {:?}", s.asked, s.last, if s.followed { "" } else { " by nobody we saw" }, word(*address))
        };
        all.iter().map(one).collect::<Vec<_>>().join("; ")
    }

    fn line(&self) -> String {
        let n = |v: &AtomicU64| v.load(Relaxed);
        format!(
            "{} words between the queues: {} waits, {} writes of the card's, {} of the processor's; {} waits for one nobody was seen to write, {} \
             writes of less than was there, {} words whose memory was gone",
            lock(&self.all).len(),
            n(&self.waits),
            n(&self.writes),
            n(&self.told),
            n(&self.strange),
            n(&self.fell),
            n(&self.gone),
        )
    }
}

#[cfg(test)]
#[path = "submit_tests.rs"]
mod tests;
