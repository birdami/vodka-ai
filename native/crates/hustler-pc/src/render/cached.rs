//! Memory the engine writes for the card and reads itself: the processor's own, with a copy on the card.
//!
//! On the console three of the frame heaps and a few pools (what is placed in the world, draws, transforms) are memory the processor keeps
//! in its caches, and the card does not look into those. So the engine says of every stretch when it is done with it, and has the caches
//! written back: of the frame heaps once a frame, in a job whose end the card waits for, and piece by piece of what is added later. (One
//! function does it, called from 33 places.)
//!
//! On a PC such memory is ordinary memory, which the card reads over the bus, and it reads much of it in small pieces: 1.5 ms of a frame at
//! 2560x1440. In the card's memory it cannot be: the processor reads that 65 times slower, and the game went at 12 frames a second. So there
//! are both, and a stretch goes to the card when the engine says that it is done.
//!
//! The engine forgets one thing, which nobody sees on the console because the caches are small there and what is in them reaches the memory
//! soon enough: the record of a draw that no batch takes ([`super::hooks`], `draw_described`). We say that for it.
//! `LARP_PC_RENDER_CACHED_CHECK=1` looks for more of that kind, in the frame heaps at each of their turns and in all of it now and then.
//!
//! Exactly the bytes that were named are copied, though the console writes back whole lines of a cache: two threads that are done with
//! neighbours in one line would else put the other's old bytes over its new ones.
//!
//! What the job copies is large, and threads go on with the lasting data in it. A cache has the newest bytes whoever writes them back; of two
//! copies the last one stays, and that may have begun first. So the job looks after each [`BLOCK`] whether somebody was done with a piece of
//! it meanwhile, and copies that block again. After a bounded number of collisions it holds off writers for one final copy.
//!
//! `LARP_PC_RENDER_LASTING_DIFF=1` opts into the lasting-data diff from dude-VIctory-lmao
//! (TrustNo1/Darner #1257 and #1292, GPL-3.0-or-later).
//! The ordinary source here comes from D3D12 mappings. `VirtualQuery` does not report whether a reservation used `MEM_WRITE_WATCH`.
//! Use a software shadow for the lasting pool, since this allocator supplies no write-watch provenance.
use std::cell::Cell;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use super::mapper::Mapper;

/// A line of a cache, and what the card's memory is best written in.
const LINE: usize = 64;
/// What the check looks at in one piece.
const PAGE: usize = 4096;
/// A large stretch is copied in blocks of this many bytes, each until nobody was at work in it.
const BLOCK: usize = 64 << 10;
/// From this many bytes on the time of a copy is taken.
const LARGE: usize = 64 << 10;
/// One stretch in [`Cached::sent`]; the bytes lie below.
const ONE: u64 = 1 << 40;
const SENT_SHARDS: usize = 32;
const UNSYNCED: u64 = u64::MAX;
const BLOCK_TRIES: usize = 8;
/// One lasting pool per arena, at most 32 MiB plus one version word per intersecting block.
const MAX_SHADOW: usize = 32 << 20;

#[repr(align(64))]
struct CacheWord(AtomicU64);

/// Visit blocks in address order, releasing each before moving on. A whole copy takes
/// `whole` before `version`, a piece takes only `version`. No frame queue lock is held here.
#[repr(align(64))]
#[derive(Default)]
struct CopyBlock {
    whole: Mutex<()>,
    version: Mutex<u64>,
}

impl CopyBlock {
    fn version(&self) -> MutexGuard<'_, u64> {
        self.version.lock().unwrap_or_else(|e| e.into_inner())
    }
}

struct LastingShadow {
    off: usize,
    bytes: Vec<u8>,
    synced: Vec<u64>,
}

impl LastingShadow {
    fn new(off: usize, len: usize) -> Option<Self> {
        if len == 0 || len > MAX_SHADOW {
            return None;
        }
        let blocks = (off + len - 1) / BLOCK - off / BLOCK + 1;
        let mut bytes = Vec::new();
        let mut synced = Vec::new();
        bytes.try_reserve_exact(len).ok()?;
        synced.try_reserve_exact(blocks).ok()?;
        bytes.resize(len, 0);
        synced.resize(blocks, UNSYNCED);
        Some(Self { off, bytes, synced })
    }
}

thread_local! {
    static LASTING_COPY: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    static SENT_SHARD: Cell<usize> = {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        Cell::new(NEXT.fetch_add(1, Relaxed) % SENT_SHARDS)
    };
}

/// Carry the exact lasting range through the synchronous Card and Space copy calls.
pub(super) fn with_lasting_copy(at: usize, bytes: usize, copy: impl FnOnce()) {
    struct Restore(Option<(usize, usize)>);

    impl Drop for Restore {
        fn drop(&mut self) {
            LASTING_COPY.set(self.0);
        }
    }

    let _restore = Restore(LASTING_COPY.replace(Some((at, bytes))));
    copy();
}

pub(super) fn is_lasting_copy(at: usize, bytes: usize) -> bool {
    LASTING_COPY.get() == Some((at, bytes))
}

fn lasting_diff_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_PC_RENDER_LASTING_DIFF").is_ok_and(|v| v.trim() == "1"))
}

// VODKA Continued, 2026-12-28. The low 40 bits can wrap in a long session
// without log output. Count the delta at each HUD sample or log reset.
#[derive(Default)]
struct Transferred {
    previous: u64,
    total: u64,
}

impl Transferred {
    fn sample(&mut self, sent: u64, reset: bool) -> u64 {
        let bytes = sent % ONE;
        self.total = self.total.wrapping_add(bytes.wrapping_sub(self.previous) % ONE);
        self.previous = if reset { 0 } else { bytes };
        self.total
    }
}

pub(crate) struct Cached {
    /// Where the processor has it, and where it finds the card's copy.
    own: usize,
    card: usize,
    len: usize,
    /// The processor does not see the card's copy: what the engine is done with goes there with the next lists ([`super::twins`]).
    twins: Option<Arc<Mapper>>,
    /// Stretches ([`ONE`] each) and bytes since the last line, packed into one word per shard.
    sent: Box<[CacheWord; SENT_SHARDS]>,
    // VODKA Continued, 2026-12-28. A log line resets each shard's packed counter.
    // Synchronize the line and HUD snapshots only, never the hot write path.
    reported_bytes: Mutex<[Transferred; SENT_SHARDS]>,
    retry_bytes: AtomicU64,
    large: AtomicU64,
    ns: AtomicU64,
    blocks: Box<[CopyBlock]>,
    /// How many blocks were copied again since the last line.
    again: AtomicU64,
    exhausted: AtomicU64,
    lasting: Option<Mutex<Option<LastingShadow>>>,
    /// With `LARP_PC_RENDER_CACHED_CHECK=1`.
    watch: Option<Watch>,
}

/// What the engine said, to find what it did not.
struct Watch {
    /// What the card must have.
    shadow: Mutex<Vec<u8>>,
    /// Who said something: the place in the engine's code, how often, and of how many bytes.
    who: Mutex<HashMap<usize, (u64, u64)>>,
    /// Pages with bytes it had not said when last looked at, each with a mark of what was in it.
    open: Mutex<Vec<(usize, u64)>>,
}

impl Watch {
    fn new(len: usize) -> Watch {
        Watch { shadow: Mutex::new(vec![0; len]), who: Mutex::default(), open: Mutex::default() }
    }

    fn shadow(&self) -> MutexGuard<'_, Vec<u8>> {
        self.shadow.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Bytes that are others now than the engine last said: where a stretch of them begins, its length, and how many of it they are.
pub(crate) type Unsaid = (usize, usize, usize);

/// Whether what the engine never said is looked for.
fn checked() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("LARP_PC_RENDER_CACHED_CHECK").is_ok_and(|v| v.trim() == "1"))
}

impl Cached {
    /// # Safety
    /// Both are `len` bytes of nought, mapped for as long as this lives, and lie alike within a [`LINE`].
    pub(crate) unsafe fn new(own: usize, card: usize, len: usize) -> Cached {
        debug_assert_eq!(own % LINE, card % LINE);
        let none = || AtomicU64::new(0);
        let blocks = (0..len.div_ceil(BLOCK)).map(|_| CopyBlock::default()).collect();
        Cached {
            own,
            card,
            len,
            twins: None,
            sent: Box::new(std::array::from_fn(|_| CacheWord(none()))),
            reported_bytes: Mutex::default(),
            retry_bytes: none(),
            large: none(),
            ns: none(),
            blocks,
            again: none(),
            exhausted: none(),
            lasting: (lasting_diff_enabled() && !checked()).then(Mutex::default),
            watch: checked().then(|| Watch::new(len)),
        }
    }

    /// The same where only the card sees its copy, which `mapper` knows as the twin of these bytes.
    ///
    /// # Safety
    /// `own` is mapped for as long as this lives.
    pub(crate) unsafe fn of_twins(own: usize, len: usize, mapper: Arc<Mapper>) -> Cached {
        // SAFETY: the caller's; the other place is never used.
        Cached { twins: Some(mapper), lasting: None, ..unsafe { Cached::new(own, own, len) } }
    }

    /// The engine is done with a stretch of memory: the card is to see it. `false`: nothing of it is in here.
    ///
    /// # Safety
    /// As the engine promises: the stretch is memory of its own, and nobody writes to it now.
    pub(crate) unsafe fn written_back(&self, at: usize, bytes: usize) -> bool {
        let Some((off, n)) = self.inside(at, bytes) else { return false };
        let began = (n >= LARGE).then(Instant::now);
        let mut from = off;
        while from < off + n {
            let block = from / BLOCK;
            let to = ((block + 1) * BLOCK).min(off + n);
            let mut version = self.blocks[block].version();
            *version = version.wrapping_add(1);
            // SAFETY: inside, and the caller is done with these bytes. Hold the gate through the store fence.
            unsafe { self.copy(from, to - from) };
            from = to;
        }
        self.said(n, began);
        true
    }

    /// The same for a large stretch in which threads may be at work: whatever they are done with, here too, the card has their newest bytes in
    /// the end.
    ///
    /// # Safety
    /// The stretch is memory of the engine's. What is written to it meanwhile is said to be done, or comes with the next call.
    pub(crate) unsafe fn written_back_whole(&self, at: usize, bytes: usize) {
        if let Some(lasting) = &self.lasting
            && is_lasting_copy(at, bytes)
        {
            // SAFETY: the caller's; the marker is set only for the lasting pool.
            unsafe { self.written_back_lasting(at, bytes, lasting) };
            return;
        }
        // SAFETY: inside; the rest is the caller's.
        self.whole(at, bytes, |off, n| unsafe { self.copy(off, n) });
    }

    /// # Safety
    /// As [`Self::written_back_whole`], over the engine's lasting pool in a directly mapped arena.
    unsafe fn written_back_lasting(&self, at: usize, bytes: usize, lasting: &Mutex<Option<LastingShadow>>) {
        let Some((off, n)) = self.inside(at, bytes) else { return };
        if n > MAX_SHADOW {
            // SAFETY: as above. An oversized copy needs no shadow lock and invalidates the blocks it overlaps.
            self.whole(at, bytes, |off, n| unsafe { self.copy(off, n) });
            return;
        }
        let began = Instant::now();
        let mut lasting = lasting.lock().unwrap_or_else(|e| e.into_inner());
        if !lasting.as_ref().is_some_and(|s| s.off == off && s.bytes.len() == n) {
            *lasting = None;
            *lasting = LastingShadow::new(off, n);
        }
        let Some(shadow) = lasting.as_mut() else {
            drop(lasting);
            // SAFETY: as above.
            self.whole(at, bytes, |off, n| unsafe { self.copy(off, n) });
            return;
        };
        let lines: DiffLines = if std::arch::is_x86_feature_detected!("avx2") { diff_lines_avx2 } else { diff_lines_scalar };
        let mut sent = 0;
        let mut from = off;
        while from < off + n {
            let block = from / BLOCK;
            let to = ((block + 1) * BLOCK).min(off + n);
            let saved = &mut shadow.bytes[from - off..to - off];
            sent += self.sync_block(block, &mut shadow.synced[block - off / BLOCK], |full| {
                // SAFETY: both mappings cover the saved range and have the same alignment. `lines` was selected for this CPU.
                unsafe { diff_copy((self.own + from) as *const u8, (self.card + from) as *mut u8, saved, full, lines) }
            });
            from = to;
        }
        drop(lasting);
        self.said(sent, Some(began));
    }

    fn sync_block(&self, block: usize, synced: &mut u64, mut copy: impl FnMut(bool) -> usize) -> usize {
        let (stable, copied) = self.retry_block(block, false, |before| {
            let full = *synced == UNSYNCED || *synced != before;
            *synced = UNSYNCED;
            copy(full)
        });
        *synced = stable;
        copied
    }

    /// `copy` copies some bytes at a place in here.
    fn whole(&self, at: usize, bytes: usize, copy: impl Fn(usize, usize)) {
        let Some((off, n)) = self.inside(at, bytes) else { return };
        let began = Instant::now();
        let mut from = off;
        while from < off + n {
            let block = from / BLOCK;
            let to = ((block + 1) * BLOCK).min(off + n);
            // A regular whole copy may overlap the lasting pool. Publish that block's change without taking the shadow lock.
            self.retry_block(block, true, |_| {
                copy(from, to - from);
                to - from
            });
            from = to;
        }
        self.said(n, Some(began));
    }

    /// Only one whole copy can have an old snapshot in flight for this block. Pieces can
    /// still finish between the two version checks until the last, serialized pass.
    fn retry_block(&self, block: usize, invalidate: bool, mut copy: impl FnMut(u64) -> usize) -> (u64, usize) {
        let block = &self.blocks[block];
        let _whole = block.whole.lock().unwrap_or_else(|e| e.into_inner());
        let mut version = block.version();
        if invalidate {
            *version = version.wrapping_add(1);
        }
        let mut transfer = |before, retry| {
            let copied = copy(before);
            if copied != 0 {
                // The card stores must reach memory before a concurrent writer can miss this check and safely copy after them.
                // SAFETY: every x86-64 processor has it.
                unsafe { std::arch::x86_64::_mm_mfence() };
                if retry {
                    self.retry_bytes.fetch_add(copied as u64, Relaxed);
                }
            }
            copied
        };
        // The caller accounts for the first pass. Retried bytes are counted separately for both paths.
        let mut first = 0;
        for attempt in 0..BLOCK_TRIES {
            let before = *version;
            drop(version);
            let copied = transfer(before, attempt != 0);
            if attempt == 0 {
                first = copied;
            }
            version = block.version();
            if *version == before {
                return (before, first);
            }
            self.again.fetch_add(1, Relaxed);
        }
        // Keep the guard from the last failed check through a fresh snapshot, store and fence.
        self.exhausted.fetch_add(1, Relaxed);
        transfer(*version, true);
        (*version, first)
    }

    /// The part of a stretch that is in here: where it begins, and its bytes.
    fn inside(&self, at: usize, bytes: usize) -> Option<(usize, usize)> {
        let (from, to) = (at.max(self.own), at.saturating_add(bytes).min(self.own + self.len));
        (from < to).then(|| (from - self.own, to - from))
    }

    /// # Safety
    /// `n` bytes at `off` are in here.
    unsafe fn copy(&self, off: usize, n: usize) {
        let from = (self.own + off) as *const u8;
        match self.twins.as_ref().and_then(|m| m.twins.as_ref()) {
            Some(twins) => twins.written(self.own + off, n),
            // SAFETY: the caller's.
            None => unsafe { send(from, (self.card + off) as *mut u8, n) },
        }
        if let Some(w) = &self.watch {
            // SAFETY: as above.
            unsafe { std::ptr::copy_nonoverlapping(from, w.shadow().as_mut_ptr().add(off), n) };
        }
    }

    fn said(&self, n: usize, began: Option<Instant>) {
        self.sent[SENT_SHARD.get()].0.fetch_add(ONE + n as u64, Relaxed);
        if let Some(began) = began {
            self.large.fetch_add(n as u64, Relaxed);
            self.ns.fetch_add(began.elapsed().as_nanos() as u64, Relaxed);
        }
    }

    /// The pages of 4 KiB with bytes that are others now than the engine last said, with a mark of what is in them.
    fn open(&self, w: &Watch) -> Vec<(usize, u64)> {
        let shadow = w.shadow();
        // SAFETY: mapped for as long as this lives; that others write to it meanwhile is what is looked for.
        let own = unsafe { std::slice::from_raw_parts(self.own as *const u8, self.len) };
        let pages = own.chunks(PAGE).zip(shadow.chunks(PAGE)).enumerate().filter(|(_, (a, b))| a != b);
        pages
            .map(|(i, (a, _))| {
                let mut mark = DefaultHasher::new();
                mark.write(a);
                (i * PAGE, mark.finish())
            })
            .collect()
    }

    /// Looks at all of it, for [`Self::forgotten`] some frames later. (There are such pages at any time: what the engine is writing for the
    /// next frame.)
    pub(crate) fn look(&self) {
        if let Some(w) = &self.watch {
            let now = self.open(w);
            *w.open.lock().unwrap_or_else(|e| e.into_inner()) = now;
        }
    }

    /// Stretches (address, length) of pages that hold what they held when last looked at, and the engine still did not say so.
    pub(crate) fn forgotten(&self) -> Vec<(usize, usize)> {
        let Some(w) = &self.watch else { return Vec::new() };
        let before: HashMap<_, _> = std::mem::take(&mut *w.open.lock().unwrap_or_else(|e| e.into_inner())).into_iter().collect();
        let mut all: Vec<(usize, usize)> = Vec::new();
        for (at, _) in self.open(w).into_iter().filter(|(at, mark)| before.get(at) == Some(mark)) {
            match all.last_mut() {
                Some((from, len)) if *from + *len == self.own + at => *len += PAGE,
                _ => all.push((self.own + at, PAGE)),
            }
        }
        all
    }

    /// Whether what the engine never said is looked for.
    pub(crate) fn watched(&self) -> bool {
        self.watch.is_some()
    }

    /// The bytes of a stretch of memory that are others now than the engine last said; what lies less than two lines apart is one.
    pub(crate) fn unsaid_of(&self, at: usize, bytes: usize) -> Vec<Unsaid> {
        let (from, to) = (at.max(self.own), at.saturating_add(bytes).min(self.own + self.len));
        let Some(w) = self.watch.as_ref().filter(|_| from < to) else { return Vec::new() };
        let shadow = w.shadow();
        // SAFETY: as in [`Self::open`].
        let own = unsafe { std::slice::from_raw_parts(from as *const u8, to - from) };
        let mut all: Vec<Unsaid> = Vec::new();
        for (i, _) in own.iter().zip(&shadow[from - self.own..to - self.own]).enumerate().filter(|(_, (a, b))| a != b) {
            match all.last_mut() {
                Some((first, len, n)) if from + i < *first + *len + 2 * LINE => (*len, *n) = (from + i + 1 - *first, *n + 1),
                _ => all.push((from + i, 1, 1)),
            }
        }
        all
    }

    /// The place in the engine's code said it is done with some bytes, if that is looked for.
    pub(crate) fn said_by(&self, by: impl FnOnce() -> usize, bytes: usize) {
        if let Some(w) = &self.watch {
            let by = by();
            let mut who = w.who.lock().unwrap_or_else(|e| e.into_inner());
            let (n, sum) = who.entry(by).or_default();
            (*n, *sum) = (*n + 1, *sum + bytes as u64);
        }
    }

    /// Who said so since the last time, the most bytes first: place in the code, how often, and of how many bytes.
    pub(crate) fn who(&self) -> Vec<(usize, u64, u64)> {
        let Some(w) = &self.watch else { return Vec::new() };
        let who = std::mem::take(&mut *w.who.lock().unwrap_or_else(|e| e.into_inner()));
        let mut all: Vec<_> = who.into_iter().map(|(by, (n, bytes))| (by, n, bytes)).collect();
        all.sort_by_key(|(_, _, bytes)| std::cmp::Reverse(*bytes));
        all
    }

    /// Its bytes.
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// A write wholly or partly mirrored here must not also be charged as a direct write.
    pub(super) fn mirrored(&self, at: usize, bytes: usize) -> usize {
        self.inside(at, bytes).map_or(0, |(_, len)| len)
    }

    pub(super) fn copied_bytes(&self) -> u64 {
        let mut reported = self.reported_bytes.lock().unwrap_or_else(|e| e.into_inner());
        let mut bytes = self.retry_bytes.load(Relaxed);
        for (shard, total) in self.sent.iter().zip(reported.iter_mut()) {
            bytes = bytes.wrapping_add(total.sample(shard.0.load(Relaxed), false));
        }
        bytes
    }

    /// For the log.
    pub(crate) fn line(&self) -> String {
        let (mut count, mut bytes) = (0, 0);
        let mut reported = self.reported_bytes.lock().unwrap_or_else(|e| e.into_inner());
        for (shard, total) in self.sent.iter().zip(reported.iter_mut()) {
            let sent = shard.0.swap(0, Relaxed);
            total.sample(sent, true);
            count += sent / ONE;
            bytes += sent % ONE;
        }
        drop(reported);
        let [large, ns, again, exhausted] = [&self.large, &self.ns, &self.again, &self.exhausted].map(|c| c.swap(0, Relaxed));
        let retry_bytes = self.retry_bytes.load(Relaxed);
        format!(
            "{} stretches the engine was done with since the last line ({} MiB) copied there, the large ones ({} MiB) in {:.1} ms, {again} blocks of them \
             again because somebody was at work there, {exhausted} serialized after retries ({retry_bytes} retry bytes total)",
            count,
            bytes >> 20,
            large >> 20,
            ns as f64 / 1e6
        )
    }
}

/// Copies into memory of the card's that the processor writes: whole lines past the caches, as that memory takes them best.
///
/// # Safety
/// Both are `bytes` long, do not overlap, and lie alike within a [`LINE`].
unsafe fn send(from: *const u8, to: *mut u8, bytes: usize) {
    let head = (from as usize).wrapping_neg() % LINE;
    let head = head.min(bytes);
    let lines = (bytes - head) / LINE * LINE;
    // SAFETY: the caller's; the parts lie one behind the other.
    unsafe {
        std::ptr::copy_nonoverlapping(from, to, head);
        if lines != 0 {
            if std::arch::is_x86_feature_detected!("avx") {
                lines_of(from.add(head), to.add(head), lines);
            } else {
                std::ptr::copy_nonoverlapping(from.add(head), to.add(head), lines);
            }
        }
        std::ptr::copy_nonoverlapping(from.add(head + lines), to.add(head + lines), bytes - head - lines);
        std::arch::x86_64::_mm_sfence();
    }
}

/// # Safety
/// As [`send`], with both on a line and whole lines of bytes.
#[target_feature(enable = "avx")]
unsafe fn lines_of(from: *const u8, to: *mut u8, bytes: usize) {
    use std::arch::x86_64::{_mm256_load_si256, _mm256_stream_si256};
    for at in (0..bytes).step_by(LINE) {
        // SAFETY: the caller's.
        unsafe {
            let (a, b) = (_mm256_load_si256(from.add(at).cast()), _mm256_load_si256(from.add(at + 32).cast()));
            _mm256_stream_si256(to.add(at).cast(), a);
            _mm256_stream_si256(to.add(at + 32).cast(), b);
        }
    }
}

type DiffLines = unsafe fn(*const u8, *mut u8, &mut [u8], bool) -> usize;

/// # Safety
/// Both mappings cover `saved.len()` bytes, are disjoint, and lie alike within a line. The CPU supports `lines`.
/// The caller must fence before checking the piece version or exposing the copy to the card.
unsafe fn diff_copy(from: *const u8, to: *mut u8, saved: &mut [u8], full: bool, lines: DiffLines) -> usize {
    let head_len = ((to as usize).wrapping_neg() % LINE).min(saved.len());
    let (head, rest) = saved.split_at_mut(head_len);
    let (body, tail) = rest.split_at_mut(rest.len() / LINE * LINE);
    let tail_at = head_len + body.len();
    // SAFETY: these are the three disjoint parts of the mappings. The body begins on a line if nonempty.
    unsafe {
        diff_fragment(from, to, head, full)
            + lines(from.add(head_len), to.add(head_len), body, full)
            + diff_fragment(from.add(tail_at), to.add(tail_at), tail, full)
    }
}

/// # Safety
/// As [`diff_copy`], for at most one line of bytes.
unsafe fn diff_fragment(from: *const u8, to: *mut u8, saved: &mut [u8], full: bool) -> usize {
    let mut snapshot = [0; LINE];
    let snapshot = &mut snapshot[..saved.len()];
    // Take one snapshot, so the card and shadow always get the same bytes even if the source changes during the pass.
    // SAFETY: the caller's bounds, and the snapshot is local.
    unsafe { std::ptr::copy_nonoverlapping(from, snapshot.as_mut_ptr(), snapshot.len()) };
    if full || snapshot != saved {
        saved.copy_from_slice(snapshot);
        // SAFETY: the caller's bounds, and the snapshot is local.
        unsafe { std::ptr::copy_nonoverlapping(snapshot.as_ptr(), to, snapshot.len()) };
        snapshot.len()
    } else {
        0
    }
}

/// # Safety
/// As [`diff_copy`], with a whole number of lines.
unsafe fn diff_lines_scalar(from: *const u8, to: *mut u8, saved: &mut [u8], full: bool) -> usize {
    saved
        .chunks_exact_mut(LINE)
        .enumerate()
        // SAFETY: each line is wholly inside the mappings.
        .map(|(i, line)| unsafe { diff_fragment(from.add(i * LINE), to.add(i * LINE), line, full) })
        .sum()
}

/// # Safety
/// As [`diff_lines_scalar`], with `to` aligned to a line and AVX2 available.
#[target_feature(enable = "avx2")]
unsafe fn diff_lines_avx2(from: *const u8, to: *mut u8, saved: &mut [u8], full: bool) -> usize {
    use std::arch::x86_64::{_mm256_and_si256, _mm256_cmpeq_epi8, _mm256_loadu_si256, _mm256_movemask_epi8, _mm256_storeu_si256, _mm256_stream_si256};
    let mut sent = 0;
    for at in (0..saved.len()).step_by(LINE) {
        // SAFETY: whole lines of each mapping, with aligned streaming stores and unaligned loads and shadow stores.
        unsafe {
            let shadow = saved.as_mut_ptr().add(at);
            let a = _mm256_loadu_si256(from.add(at).cast());
            let b = _mm256_loadu_si256(from.add(at + 32).cast());
            if !full {
                let a_eq = _mm256_cmpeq_epi8(a, _mm256_loadu_si256(shadow.cast()));
                let b_eq = _mm256_cmpeq_epi8(b, _mm256_loadu_si256(shadow.add(32).cast()));
                if _mm256_movemask_epi8(_mm256_and_si256(a_eq, b_eq)) == -1 {
                    continue;
                }
            }
            _mm256_storeu_si256(shadow.cast(), a);
            _mm256_storeu_si256(shadow.add(32).cast(), b);
            _mm256_stream_si256(to.add(at).cast(), a);
            _mm256_stream_si256(to.add(at + 32).cast(), b);
            sent += LINE;
        }
    }
    sent
}

#[cfg(test)]
mod tests {
    use super::*;

    #[repr(align(64))]
    struct Memory([u8; 1 << 14]);

    #[test]
    fn samples_follow_packed_bytes_through_wrap_and_log_reset() {
        let mut t = Transferred::default();
        assert_eq!(t.sample(3 * ONE - 5, false), ONE - 5);
        assert_eq!(t.sample(5 * ONE + 3, false), ONE + 3);
        assert_eq!(t.sample(6 * ONE + 4, true), ONE + 4);
        assert_eq!(t.sample(0, true), ONE + 4);
        assert_eq!(t.sample(ONE + 7, false), ONE + 11);
    }

    #[test]
    fn concurrent_log_snapshots_do_not_lose_hud_bytes() {
        let (own, mut card) = (Memory([0; 1 << 14]), Memory([0; 1 << 14]));
        // SAFETY: both arrays remain alive until all workers have finished.
        let c = unsafe { Cached::new(own.0.as_ptr() as usize, card.0.as_mut_ptr() as usize, own.0.len()) };
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..4096 { c.said(64, None); }
                });
            }
            scope.spawn(|| {
                for _ in 0..64 { let _ = c.line(); }
            });
            let mut previous = 0;
            for _ in 0..1024 {
                let total = c.copied_bytes();
                assert!(total >= previous);
                previous = total;
            }
        });
        assert_eq!(c.copied_bytes(), 4 * 4096 * 64);
    }

    #[test]
    fn exactly_what_the_engine_names_is_copied() {
        let (mut own, mut card) = (Box::new(Memory([0; 1 << 14])), Box::new(Memory([0; 1 << 14])));
        own.0.iter_mut().enumerate().for_each(|(i, b)| *b = (i * 7 % 251 + 1) as u8);
        let at = own.0.as_ptr() as usize;
        // The memory in here begins a line into the test's and ends a line before its end.
        let (from, len) = (at + LINE, own.0.len() - 2 * LINE);
        // SAFETY: the test's memory, which outlives it.
        let mut c = unsafe { Cached::new(from, card.0.as_mut_ptr() as usize + LINE, len) };
        c.watch = Some(Watch::new(len));
        let mut must = vec![0u8; own.0.len()];
        // Within a line, over the edge of one, whole ones, many with a piece at both ends, and nothing.
        for (off, n) in [(70, 5), (190, 10), (256, 128), (1001, 3333), (5000, 0)] {
            // SAFETY: as above.
            assert_eq!(unsafe { c.written_back(at + off, n) }, n != 0);
            must[off..off + n].copy_from_slice(&own.0[off..off + n]);
            assert!(card.0[..] == must[..], "{off}+{n}");
        }
        // What begins before the memory or ends behind it: the part inside. What lies outside: nothing.
        let end = own.0.len();
        for (off, n, inside) in [(0, 80, LINE..80), (end - 100, 100, end - 100..end - LINE), (0, LINE, 0..0), (end - LINE, 64, 0..0)] {
            // SAFETY: as above.
            assert_eq!(unsafe { c.written_back(at + off, n) }, !inside.is_empty());
            must[inside.clone()].copy_from_slice(&own.0[inside]);
            assert!(card.0[..] == must[..], "{off}+{n}");
        }
        let total = c.copied_bytes();
        assert_eq!(total, 5 + 10 + 128 + 3333 + 16 + 36);
        assert_eq!(c.mirrored(at, 80), 16);
        assert_eq!(c.mirrored(at, LINE), 0);
        let line = c.line();
        assert!(line.starts_with("6 stretches the engine was done with since the last line (0 MiB)"), "{line}");
        assert!(c.line().starts_with("0 stretches"));
        assert_eq!(c.copied_bytes(), total);
        // Everything said: nothing is missing. A byte written and not said: its page is.
        // SAFETY: as above.
        unsafe { c.written_back(from, len) };
        assert_eq!(c.copied_bytes(), total + len as u64);
        c.look();
        assert_eq!((c.forgotten(), c.unsaid_of(from, len)), (vec![], vec![]));
        for i in [5000, 5007, 5200] {
            own.0[LINE + i] ^= 1;
        }
        assert_eq!(c.unsaid_of(from, len), vec![(from + 5000, 8, 2), (from + 5200, 1, 1)]);
        assert_eq!((c.unsaid_of(from + 4990, 10), c.unsaid_of(from + 5001, 100)), (vec![], vec![(from + 5007, 1, 1)]));
        // Two pages with something new, one of which goes on changing: the other was forgotten.
        own.0[LINE + 9000] ^= 1;
        c.look();
        own.0[LINE + 9001] ^= 1;
        assert_eq!((c.forgotten(), c.forgotten()), (vec![(from + 4096, 4096)], vec![]));
        // Who said what, once.
        [(7, 100), (9, 5000), (7, 200)].into_iter().for_each(|(by, n)| c.said_by(|| by, n));
        assert_eq!((c.who(), c.who()), (vec![(9, 1, 5000), (7, 2, 300)], vec![]));
    }

    /// Somebody changes a word and is done with it between the moment a block is read and the one it is written to the card.
    #[test]
    fn the_newest_bytes_stay_whoever_copies_last() {
        const LEN: usize = 3 * BLOCK + 4096;
        let room = || vec![0u64; LEN / 8 + 8];
        let (own, card) = (room(), room());
        let line = |v: &[u64]| (v.as_ptr() as usize).next_multiple_of(LINE);
        let (from, to) = (line(&own), line(&card));
        // SAFETY: the test's memory, which outlives it.
        let c = unsafe { Cached::new(from, to, LEN) };
        let words = |at: usize| (0..LEN / 4).map(move |i| unsafe { ((at + 4 * i) as *const u32).read_volatile() });
        let word = |off: usize, value: u32| unsafe { ((from + off) as *mut u32).write_volatile(value) };
        let blocks = Mutex::new(Vec::new());
        // SAFETY: as above, for all of these; nobody but this thread is there.
        c.whole(from, LEN, |off, n| unsafe {
            let read = std::slice::from_raw_parts((from + off) as *const u8, n).to_vec();
            let mut blocks = blocks.lock().unwrap();
            blocks.push(off / BLOCK);
            match blocks[..] {
                // In the block at work: twice, so that it is copied three times. In one that comes later, and in one that is over.
                [0] | [0, 0] => (word(8, 5 + blocks.len() as u32), c.written_back(from + 8, 4)),
                [0, 0, 0] => (word(BLOCK + 8, 8), c.written_back(from + BLOCK + 8, 4)),
                [0, 0, 0, 1] => (word(12, 9), c.written_back(from + 12, 4)),
                _ => ((), true),
            };
            std::ptr::copy_nonoverlapping(read.as_ptr(), (to + off) as *mut u8, n);
        });
        assert_eq!(*blocks.lock().unwrap(), [0, 0, 0, 1, 2, 3]);
        // Four 4-byte writes, the whole range, and exactly two retried blocks.
        assert_eq!(c.copied_bytes(), (LEN + 16 + 2 * BLOCK) as u64);
        assert_eq!(words(to).take(4).collect::<Vec<_>>(), [0, 0, 7, 9]);
        assert!(words(from).eq(words(to)), "old bytes over new ones");
        let line = c.line();
        assert!(line.starts_with("5 stretches") && line.contains(", 2 blocks of them again"), "{line}");
        // A stretch within: just that.
        // SAFETY: as above.
        unsafe {
            (0..LEN / 4).for_each(|i| ((from + 4 * i) as *mut u32).write(77));
            c.written_back_whole(from + BLOCK - 100, BLOCK + 200);
        }
        let there: Vec<_> = words(to).enumerate().filter(|(_, w)| *w == 77).map(|(i, _)| i).collect();
        assert_eq!((there[0], there.len(), there[there.len() - 1]), ((BLOCK - 100) / 4, (BLOCK + 200) / 4, (2 * BLOCK + 100) / 4 - 1));
    }

    #[test]
    fn lasting_range_is_exact_and_scoped_to_the_calling_thread() {
        with_lasting_copy(64, 128, || {
            assert!(is_lasting_copy(64, 128));
            assert!(!is_lasting_copy(65, 127));
            std::thread::spawn(|| assert!(!is_lasting_copy(64, 128))).join().unwrap();
            let inner = std::panic::catch_unwind(|| with_lasting_copy(256, 32, || {
                assert!(is_lasting_copy(256, 32));
                assert!(!is_lasting_copy(64, 128));
                std::panic::resume_unwind(Box::new(()));
            }));
            assert!(inner.unwrap_err().is::<()>());
            assert!(is_lasting_copy(64, 128));
        });
        assert!(!is_lasting_copy(64, 128));
    }

    #[test]
    fn lasting_copies_respect_the_opt_in_and_report_actual_bytes_across_log_resets() {
        let (mut own, mut card) = (Memory([0; 1 << 14]), Memory([0; 1 << 14]));
        let from = own.0.as_mut_ptr() as usize;
        // SAFETY: both disjoint aligned buffers live until the last copy.
        let cached = unsafe { Cached::new(from, card.0.as_mut_ptr() as usize, own.0.len()) };
        let enabled = std::env::var("LARP_PC_RENDER_LASTING_DIFF").is_ok_and(|v| v.trim() == "1") && !checked();
        let lasting = || {
            // SAFETY: both buffers cover these two lines and no other thread accesses them.
            with_lasting_copy(from, 2 * LINE, || unsafe { cached.written_back_whole(from, 2 * LINE) });
            cached.copied_bytes()
        };
        assert_eq!(lasting(), 128);
        assert!(cached.line().starts_with("1 stretches"));
        assert_eq!(lasting(), if enabled { 128 } else { 256 });
        own.0[LINE] = 7;
        assert_eq!(lasting(), if enabled { 192 } else { 384 });
        assert_eq!(&card.0[..2 * LINE], &own.0[..2 * LINE]);
    }

    #[test]
    fn lasting_copy_sends_only_dirty_lines_and_clips_partial_blocks() {
        #[repr(align(64))]
        struct Arena([u8; 2 * BLOCK]);

        let (mut own, mut card) = (Box::new(Arena([0x44; 2 * BLOCK])), Box::new(Arena([0; 2 * BLOCK])));
        let from = own.0.as_mut_ptr() as usize;
        // SAFETY: aligned disjoint test buffers live until after `cached`.
        let mut cached = unsafe { Cached::new(from, card.0.as_mut_ptr() as usize, own.0.len()) };
        cached.lasting = Some(Mutex::default());
        cached.watch = None;
        let (start, end) = (3, BLOCK + LINE + 17);
        let lasting = || {
            let before = cached.copied_bytes();
            with_lasting_copy(from + start, end - start, || {
                // SAFETY: mapped test bytes with no other writers.
                unsafe { cached.written_back_whole(from + start, end - start) };
            });
            cached.copied_bytes() - before
        };

        assert_eq!(lasting(), (end - start) as u64);
        assert_eq!(lasting(), 0);
        for i in [start, BLOCK - 1, end - 1] {
            own.0[i] ^= 0xff;
        }
        assert_eq!(lasting(), (LINE - start + LINE + 17) as u64);
        assert_eq!(&card.0[start..end], &own.0[start..end]);
        assert!(card.0[..start].iter().chain(&card.0[end..]).all(|&byte| byte == 0));

        // A non-lasting copy can update the card and then see the source revert to the shadow's old value.
        let at = BLOCK + 7;
        own.0[at] ^= 0xff;
        // SAFETY: this byte is mapped in the test buffer and nobody else writes to it.
        unsafe { cached.written_back_whole(from + at, 1) };
        assert_eq!(card.0[at], own.0[at]);
        own.0[at] ^= 0xff;
        assert_eq!(lasting(), (end - BLOCK) as u64);
        assert_eq!(&card.0[start..end], &own.0[start..end]);
        assert_eq!(lasting(), 0);

        // A piece spanning a block boundary must invalidate both halves, even if the source reverts.
        let before = cached.copied_bytes();
        own.0[BLOCK - 1] ^= 1;
        own.0[BLOCK] ^= 1;
        // SAFETY: both bytes belong to the test buffers and the writer has finished.
        assert!(unsafe { cached.written_back(from + BLOCK - 1, 2) });
        assert_eq!(cached.copied_bytes(), before + 2);
        assert_eq!(&card.0[start..end], &own.0[start..end]);
        own.0[BLOCK - 1] ^= 1;
        own.0[BLOCK] ^= 1;
        assert_eq!(lasting(), (end - start) as u64);
        assert_eq!(&card.0[start..end], &own.0[start..end]);
        assert_eq!(lasting(), 0);
    }

    #[test]
    fn lasting_diff_scalar_and_avx2_match_byte_for_byte() {
        let backends: &[DiffLines] = if std::arch::is_x86_feature_detected!("avx2") {
            &[diff_lines_scalar, diff_lines_avx2]
        } else {
            &[diff_lines_scalar]
        };
        for (start, len) in [(0usize, 0usize), (17, 19), (17, 174), (63, 2), (64, 183), (7, 4093)] {
            let end = start + len;
            let mut own = Box::new(Memory([0xaa; 1 << 14]));
            for i in [start, start + len / 2, end.saturating_sub(1)] {
                own.0[i] = (i % 241) as u8;
            }
            let mut scalar = None;
            for &lines in backends {
                let mut card = Box::new(Memory([0; 1 << 14]));
                card.0[start..end].fill(0xaa);
                let mut shadow = vec![0xaa; len];
                // SAFETY: both buffers are aligned and cover the range. `lines` is supported by this CPU.
                let copied = unsafe {
                    let copied = diff_copy(own.0.as_ptr().add(start), card.0.as_mut_ptr().add(start), &mut shadow, false, lines);
                    std::arch::x86_64::_mm_mfence();
                    copied
                };
                assert_eq!(&card.0[start..end], &own.0[start..end]);
                assert_eq!(shadow, own.0[start..end]);
                assert!(card.0[..start].iter().chain(&card.0[end..]).all(|&byte| byte == 0));
                assert_eq!(*scalar.get_or_insert(copied), copied);
            }
        }
    }

    #[test]
    fn lasting_block_retries_when_a_concurrent_piece_copy_would_be_overwritten() {
        use std::sync::mpsc;
        use std::time::Duration;

        let (mut own, mut card) = (Box::new(Memory([11; 1 << 14])), Box::new(Memory([0; 1 << 14])));
        let (from, to) = (own.0.as_mut_ptr() as usize, card.0.as_mut_ptr() as usize);
        // SAFETY: mapped test buffers stay alive and share the same alignment.
        let mut cached = unsafe { Cached::new(from, to, own.0.len()) };
        cached.lasting = Some(Mutex::default());
        cached.watch = None;
        let (read, received) = mpsc::channel();
        let (updated, finished) = mpsc::channel();
        let cached = &cached;
        std::thread::scope(|scope| {
            scope.spawn(move || {
                received.recv_timeout(Duration::from_secs(5)).unwrap();
                // SAFETY: the main thread took its snapshot and waits until this write and copy finish.
                unsafe {
                    (from as *mut u8).write(27);
                    assert!(cached.written_back(from, 1));
                }
                updated.send(()).unwrap();
            });
            let (mut synced, mut attempts) = (0, 0);
            cached.sync_block(0, &mut synced, |full| {
                // SAFETY: no other access until the first snapshot is taken, and the channels order the concurrent copy.
                let snapshot = unsafe { (from as *const u8).read() };
                assert_eq!(full, attempts != 0);
                if attempts == 0 {
                    read.send(()).unwrap();
                    finished.recv_timeout(Duration::from_secs(5)).unwrap();
                }
                // SAFETY: the concurrent copy has finished.
                unsafe { (to as *mut u8).write(snapshot) };
                attempts += 1;
                1
            });
            assert_eq!((synced, attempts), (1, 2));
        });
        assert_eq!(card.0[0], 27);
    }

    #[test]
    fn exhausted_block_recovers_before_the_same_frame_is_told() {
        use std::sync::mpsc;
        use std::time::Duration;

        const BURST: usize = 128;
        const UPDATES: usize = BLOCK_TRIES * BURST;
        for lasting in [false, true] {
            let (mut own, mut card) = (Memory([0; 1 << 14]), Memory([0; 1 << 14]));
            let (from, to) = (own.0.as_mut_ptr() as usize, card.0.as_mut_ptr() as usize);
            // SAFETY: disjoint, aligned buffers outlive the scoped writer and the frame.
            let cached = unsafe { Cached::new(from, to, own.0.len()) };
            let cached = &cached;
            let (request, requests) = mpsc::channel();
            let (done, finished) = mpsc::channel();
            let attempts = Cell::new(0);
            let told = Cell::new(false);
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    for attempt in 0..=BLOCK_TRIES {
                        requests.recv_timeout(Duration::from_secs(5)).unwrap();
                        assert!(cached.blocks[0].whole.try_lock().is_err());
                        if attempt == BLOCK_TRIES {
                            // No overlapping piece can enter between the final snapshot and store.
                            assert!(cached.blocks[0].version.try_lock().is_err());
                        } else {
                            for i in 1..=BURST {
                                // SAFETY: the reader has taken its snapshot and waits for this entire burst.
                                unsafe {
                                    (from as *mut u32).write((attempt * BURST + i) as u32);
                                    assert!(cached.written_back(from, 4));
                                }
                            }
                        }
                        done.send(()).unwrap();
                    }
                });
                let race = || {
                    // SAFETY: the channels order every read and write in these test buffers.
                    let snapshot = unsafe { (from as *const u32).read() };
                    request.send(()).unwrap();
                    finished.recv_timeout(Duration::from_secs(5)).unwrap();
                    // Reproduce the stale store even on the last optimistic attempt.
                    // SAFETY: the writer has finished this burst and is waiting or done.
                    unsafe { (to as *mut u32).write(snapshot) };
                    attempts.set(attempts.get() + 1);
                };
                super::super::turns::tests::publish_once(
                    || {
                        if lasting {
                            let mut synced = 0;
                            let sent = cached.sync_block(0, &mut synced, |full| {
                                assert_eq!(full, attempts.get() != 0);
                                race();
                                4
                            });
                            cached.said(sent, None);
                            assert_eq!(synced, UPDATES as u64);
                        } else {
                            cached.whole(from, 4, |_, _| race());
                        }
                    },
                    || {
                        // SAFETY: the final writer handshake is complete and both mappings are still alive.
                        let (source, dest) = unsafe { ((from as *const u32).read(), (to as *const u32).read()) };
                        assert_eq!((source, dest), (UPDATES as u32, UPDATES as u32));
                        assert!(!told.replace(true));
                    },
                );
            });
            assert!(told.get());
            assert_eq!(attempts.get(), BLOCK_TRIES + 1);
            assert_eq!(cached.exhausted.load(Relaxed), 1);
            assert_eq!(cached.again.load(Relaxed), BLOCK_TRIES as u64);
            assert_eq!(cached.retry_bytes.load(Relaxed), (4 * BLOCK_TRIES) as u64);
            assert_eq!(cached.copied_bytes(), (4 * (UPDATES + BLOCK_TRIES + 1)) as u64);
        }
    }

    #[test]
    fn lasting_shadow_rejects_oversized_ranges() {
        assert!(LastingShadow::new(0, MAX_SHADOW + 1).is_none());
    }
}
