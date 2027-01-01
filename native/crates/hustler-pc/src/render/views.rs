// VODKA Continued, 2026-12-29. Keep one CPU word per persistent table entry.
// VODKA Continued, 2026-12-27. Native rendering and settings integration for PR #340. See native/NOTICE.md for credits.
// VODKA Continued, 2026-12-26. Check piece extents without cloning the heap.
// VODKA Continued, 2026-12-26. Isolate tests sharing the renderer device and counters.
// VODKA Continued, 2026-12-26. Adapted from hungryshark (HungrySharkNet), Darner #1194, GPL-3.0-or-later.
// https://git.gtahub.st/TrustNo1/Darner/pulls/1194 at 69d463b029de552d16c9d44233fd8d6751d39980
// VODKA Continued, 2026-12-26. Adapted from hungryshark (HungrySharkNet), Darner #1206, GPL-3.0-or-later.
// https://git.gtahub.st/TrustNo1/Darner/pulls/1206 at d0f91604ddd00414ad240f88d6b1d25c5a5cac57 and 1778afb573cc374e8098aec8e16032d9e3d7ea4f
// VODKA Continued, 2026-12-26. Adapted from hungryshark (HungrySharkNet), Darner #1193, GPL-3.0-or-later.
// https://git.gtahub.st/TrustNo1/Darner/pulls/1193 at 230ff94b68fa7623a162028eb751fe79b9acaf90
//! Every view the game's programs can ask for, by the number they ask with (`docs/PC_RENDER.md`, "Views").
//!
//! The engine keeps its persistent views in one heap and names a view by its place there; the finished programs index the card's heap
//! with the same number. So slot `n` here is record `n` there, written when the engine writes the record ([`Views::record`], from the one
//! function every creator ends in). Behind the title's slots lie ours: the arena as one raw view, the four views every signature has
//! (tables, shifts, a null, strides), and a ring for the views of one draw ([`Blocks`]).
//!
//! Each frame has its own shader-visible heap ([`frames`]). File arrivals change only the CPU heap. Direct material
//! lookups see the frame's snapshot; draws naming the file explicitly can use a newer ring copy immediately.
//!
//! A program gets its views by a table of **words**, one for each entry: the slot's number, for a raw view with its shift, or the short
//! address of constants. The engine's ready tables are runs of its persistent records, so the words of all of those, in their order, are
//! those tables' words already ([`Views::table`]): nothing is copied for them, and a record written anew is right in every table.
//!
//! What the engine puts into a ready table is as a rule a copy of another persistent record, once a frame each. The place in the table has
//! no view of its own then: its words name the other's ([`Views::entry`], [`Places`]). A persistent view itself is always in the slot with its
//! place's number, for programs that find that number in the game's data.
//!
//! A texture of the game's files can take milliseconds to be there: its slot holds nothing until it is. All of them are ours ([`Files`], which
//! tells the slots when something has come, [`Shows`]): those the engine streams, those it loads with a resource, and those it writes itself into
//! memory of its own. A texture the game draws or computes is made when it first does ([`Textures::of`]): its slots hold nothing until then
//! ([`Views::born`]).

mod frames;
use frames::Publication;
pub(super) use frames::Visible;

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use super::decode::{self, BufferView, Form, Why};
use super::fast::Map;
use super::files::{self, FileTexture, Files, Seen, Shows};
use super::places::Places;
use super::rays::Rays;
use super::records::{self, SHAPES, Says, Shapes, Words};
use super::resources::{self, Hears, Name, What};
use super::samplers::{self, Samplers};
use super::slow::{self, On};
use super::space::{Space, Wants};
use super::textures::{Shape, Tex, Textures, as_desc};
use crate::d3d::err;
use crate::system::pieces;
use crate::title::get;

/// Slots of the title's records (`view_heap_layout.hlsli`: the numbers are built into the programs).
pub(crate) const TITLE: u32 = 606_782;
/// A view of nothing.
pub(crate) const NULL: u32 = 606_782;
/// The first 2 GiB of the title's space as one raw view: the arena, whose pieces are named by their address in the table's word.
pub(crate) const ARENA: u32 = 606_783;
/// t252..t255 of every root signature.
pub(crate) const SYSTEM: u32 = 606_784;
const RING: u32 = SYSTEM + 4;
pub(crate) const SLOTS: u32 = 1_000_000;
/// Views a recorder takes at a time.
pub(crate) const BLOCK: u32 = 256;
/// Bytes the arena's view shows.
pub(crate) const ARENA_BYTES: u64 = 0x7fff_0000;
/// Samplers of the title's heap.
pub(crate) const SAMPLERS: u32 = 128;
/// Samplers of ours: programs name them by number too, some with a number of up to eleven bits.
const SAMPLER_SLOTS: u32 = 2048;
/// Frames after which no list reads a view that was written over, or a place that was given back.
pub(super) const FRAMES: u64 = 6;
/// The same for a block of the ring. (The engine lets the card fall two frames behind at most: it has its ready tables twice.)
const RING_FRAMES: usize = 4;
/// How long after a buffer's views the engine has said that it made the buffer.
const ANNOUNCED: Duration = Duration::from_micros(200);
/// The bytes of the persistent records' words at the beginning of the tables' buffer: once plain, once with the shifts of raw views.
pub(crate) const WORDS: u64 = (2 * 4 * TITLE as u64).next_multiple_of(65536);
/// What the shift list says of a slot that shows a structure for rays (the translator's `SHIFT_STRUCTURE`). The programs that pick one by the
/// number of its slot trace no rays through any other: to a card another view is an address of a structure like any, and it may never come back.
const TRACED: u32 = 0x80;
// VODKA Continued, 2026-12-31. Keep the short address or the mapped view state in one word.
/// Shadow flags for slots without a short address. A short address always has zero shift and stride.
// Put the dword shift in bits 28 and 29, where packed tables need it.
const SHIFT_BITS: u32 = 0x0f << 26;
const TRACED_BIT: u32 = 1 << 30;
const SHIFT_OTHER: u32 = 1 << 25;
const SHIFT_STATE: u32 = SHIFT_BITS | TRACED_BIT | SHIFT_OTHER;
// The upper byte is also the per-heap shadow. The low bits keep the exact byte
// shift for the next heap, including unaligned views and TRACED.
const SHADOW_AT: u32 = 24;
const STRIDE_BIT: u32 = 1 << SHADOW_AT;
/// A word with this bit names bytes: the rest is a short address divided by 16.
pub(crate) const BYTES: u32 = 1 << 31;

#[inline]
fn mapped_state(details: u32) -> u32 {
    if details & BYTES == 0 { details } else { 0 }
}

#[inline]
fn shift_state(shift: u32) -> u32 {
    if shift == TRACED {
        TRACED_BIT
    } else if shift < 16 {
        shift << 26
    } else {
        SHIFT_OTHER
    }
}

#[inline]
fn table_word(slot: u32, details: u32, packed: bool) -> u32 {
    if details & BYTES != 0 {
        details
    } else if packed {
        slot | (details & (3 << 28))
    } else {
        slot
    }
}

/// The word that names constants or raw bytes at a short address.
#[inline]
pub(crate) fn short_word(short: u64) -> u32 {
    BYTES | (short / 16) as u32
}

/// The destination is locked by Places::making or still being initialized.
/// Sample the lender once. A short address names both words in full.
#[inline]
fn changed_plain(previous: &AtomicU32, slot: u32, packed: u32) -> Option<u32> {
    if previous.load(Relaxed) == packed {
        return None;
    }
    previous.store(packed, Relaxed);
    Some(if packed & BYTES != 0 { packed } else { slot })
}

/// The unsigned format with the layout of a 16-bit float or signed one.
fn unsigned_twin(format: u32) -> Option<u32> {
    match format {
        10 | 14 => Some(12),
        34 | 38 => Some(36),
        54 | 59 => Some(57),
        _ => None,
    }
}

/// Bytes ever made of them.
pub(super) static MAPPED: AtomicU64 = AtomicU64::new(0);

/// A buffer of ours the processor writes in place.
pub(crate) struct Mapped {
    pub(crate) resource: ID3D12Resource,
    pub(crate) va: u64,
    pub(crate) cpu: usize,
    pub(crate) bytes: u64,
    /// Its address in the title's space, below [`super::space::SHORT`] (0: it has none).
    pub(crate) short: u64,
}

impl Mapped {
    pub(crate) fn new(device: &ID3D12Device, bytes: u64) -> Result<Mapped, String> {
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: bytes,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let props = super::space::upload(device);
        let mut r: Option<ID3D12Resource> = None;
        // SAFETY: a plain creation, mapped for good.
        unsafe {
            device.CreateCommittedResource(&props, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut r).map_err(err("a mapped buffer"))?;
            let resource = r.ok_or("no buffer")?;
            let mut cpu = std::ptr::null_mut();
            resource.Map(0, None, Some(&mut cpu)).map_err(err("its mapping"))?;
            MAPPED.fetch_add(bytes, Relaxed);
            Ok(Mapped { va: resource.GetGPUVirtualAddress(), cpu: cpu as usize, resource, bytes, short: 0 })
        }
    }

    #[inline]
    pub(crate) fn put(&self, entry: u32, word: u32) {
        debug_assert!(u64::from(entry) * 4 < self.bytes);
        // SAFETY: inside the mapping, which lives as long as we do.
        unsafe { (self.cpu as *mut u32).add(entry as usize).write_volatile(word) }
    }
}

// SAFETY: the resource is free-threaded, the rest numbers.
unsafe impl Send for Mapped {}
// SAFETY: as above.
unsafe impl Sync for Mapped {}

/// Collect adjacent source slots in order, up to one batch of ranges.
/// The destination is a single continuous span of the ring.
const COPY_RANGES: usize = 16;

#[inline]
fn copy_ranges(
    slots: &[u32],
    handle: impl Fn(u32) -> D3D12_CPU_DESCRIPTOR_HANDLE,
    starts: &mut [D3D12_CPU_DESCRIPTOR_HANDLE; COPY_RANGES],
    sizes: &mut [u32; COPY_RANGES],
) -> (usize, usize) {
    let (mut used, mut ranges) = (0, 0);
    while used < slots.len() && ranges < COPY_RANGES {
        let first = slots[used];
        let begin = used;
        used += 1;
        while used < slots.len() && slots[used] == slots[used - 1] + 1 {
            used += 1;
        }
        starts[ranges] = handle(first);
        sizes[ranges] = (used - begin) as u32;
        ranges += 1;
    }
    (used, ranges)
}

/// A heap by its numbers.
struct Heap {
    heap: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: usize,
}

impl Heap {
    fn new(device: &ID3D12Device, kind: D3D12_DESCRIPTOR_HEAP_TYPE, count: u32, seen: bool) -> Result<Heap, String> {
        let flags = if seen { D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE } else { D3D12_DESCRIPTOR_HEAP_FLAG_NONE };
        // SAFETY: plain creations and queries.
        unsafe {
            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: count, Flags: flags, NodeMask: 0 })
                .map_err(err("a descriptor heap"))?;
            let gpu = if seen { heap.GetGPUDescriptorHandleForHeapStart().ptr } else { 0 };
            Ok(Heap { cpu: heap.GetCPUDescriptorHandleForHeapStart().ptr, gpu, step: device.GetDescriptorHandleIncrementSize(kind) as usize, heap })
        }
    }
    #[inline]
    fn at(&self, slot: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: self.cpu + slot as usize * self.step }
    }
    #[inline]
    fn card(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        D3D12_GPU_DESCRIPTOR_HANDLE { ptr: self.gpu + u64::from(slot) * self.step as u64 }
    }
}

// SAFETY: descriptor heaps are free-threaded; writes to one slot at a time are the caller's to order.
unsafe impl Send for Heap {}
// SAFETY: as above.
unsafe impl Sync for Heap {}

/// Blocks of something used round and round, each for some frames.
pub(crate) struct Blocks {
    count: u64,
    next: AtomicU64,
    /// Blocks before this one are free again.
    done: AtomicU64,
    /// Where each of the last frames ended.
    ends: Mutex<VecDeque<u64>>,
    /// Requests beyond the capacity of the ring.
    pub(crate) over: AtomicU64,
    pub(crate) most: AtomicU64,
}

impl Blocks {
    pub(crate) fn new(count: u64) -> Blocks {
        Blocks {
            count,
            next: AtomicU64::new(0),
            done: AtomicU64::new(0),
            ends: Mutex::new(VecDeque::new()),
            over: AtomicU64::new(0),
            most: AtomicU64::new(0),
        }
    }
    pub(crate) fn take(&self) -> u64 {
        let n = self.next.fetch_add(1, Relaxed);
        if n - self.done.load(Relaxed) >= self.count {
            self.over.fetch_add(1, Relaxed);
        }
        n % self.count
    }

    /// A cached descriptor can still name every live block. Never wrap over one.
    pub(super) fn try_take(&self) -> Option<u64> {
        let block = self.next.fetch_update(Relaxed, Relaxed, |n| {
            (n.saturating_sub(self.done.load(Acquire)) < self.count).then_some(n + 1)
        });
        match block {
            Ok(n) => Some(n % self.count),
            Err(_) => {
                self.over.fetch_add(1, Relaxed);
                None
            }
        }
    }

    pub(crate) fn frame(&self) {
        let mut ends = self.ends.lock().unwrap_or_else(|e| e.into_inner());
        let next = self.next.load(Relaxed);
        self.most.fetch_max(next - ends.back().copied().unwrap_or(0), Relaxed);
        ends.push_back(next);
        if ends.len() > RING_FRAMES {
            self.done.store(ends.pop_front().unwrap_or(0), Release);
        }
    }
}

/// Copies of constants that lie where the programs cannot name them, each as long as a slot shows it.
struct Copies {
    memory: Mapped,
    /// Places that are free, by size (256 bytes and its doubles), and where nothing was ever put.
    free: [Vec<u64>; 9],
    next: u64,
    /// The copy a slot shows: its size and its place.
    of: HashMap<u32, (usize, u64)>,
    /// Copies no slot shows any more, and since when.
    old: VecDeque<(u64, usize, u64)>,
    /// Some of the frame's: where they are from and a sum of what was there, to see whether the engine still writes there.
    look: Vec<(u64, u32, u64)>,
}

/// Bytes for all of them. (Of the title's own memory constants are hardly ever shown: in 25 minutes of play not once.)
const COPIES: u64 = 8 << 20;
/// Copies of a frame that are looked at again.
const LOOKS: usize = 64;

impl Copies {
    /// A place for `size` bytes that `slot` shows from now on.
    fn place(&mut self, slot: u32, size: u32, frame: u64) -> Option<u64> {
        let class = (size.next_power_of_two().max(256) / 256).trailing_zeros() as usize;
        let at = match self.free.get_mut(class)?.pop() {
            Some(at) => at,
            None if self.next + (256 << class) <= self.memory.bytes => {
                self.next += 256 << class;
                self.next - (256 << class)
            }
            None => return None,
        };
        if let Some((class, at)) = self.of.insert(slot, (class, at)) {
            self.old.push_back((frame, class, at));
        }
        Some(at)
    }

    fn frame(&mut self, now: u64) {
        while self.old.front().is_some_and(|(since, ..)| since + FRAMES <= now) {
            let (_, class, at) = self.old.pop_front().expect("just seen");
            self.free[class].push(at);
        }
    }
}

/// A sum over the title's bytes.
///
/// # Safety
/// They are readable.
unsafe fn sum(address: u64, size: u32) -> u64 {
    // SAFETY: the caller's.
    let bytes = unsafe { std::slice::from_raw_parts(address as *const u8, size as usize) };
    bytes.chunks(8).fold(0xcbf2_9ce4_8422_2325, |sum, c| {
        let mut w = [0; 8];
        w[..c.len()].copy_from_slice(c);
        (sum ^ u64::from_le_bytes(w)).wrapping_mul(0x100_0000_01b3).rotate_left(23)
    })
}

/// What a slot's view shows, alive as long as the slot says so.
#[derive(Clone)]
enum Keep {
    Ours(Arc<Tex>, How),
    File(FileTexture),
    /// A registered file slot showing a null SRV of this dimension.
    Pending(u32),
}

/// Retired views only keep the resource alive. Their words and plane are no longer read.
enum Retired {
    Ours(Arc<Tex>),
    File { _place: Arc<super::files_card::Made> },
}

/// How a slot shows a texture of ours: the view's words as the card takes them, and which plane they are of.
#[derive(Clone, Copy)]
struct How {
    words: [u32; 10],
    plane: u32,
    unordered: bool,
}

/// A file view has been published and needs a copy on first use.
const UNCOPIED: u64 = 1;

/// How long work that is done only once waits for a texture whose bytes are on their way ([`Views::bring`]).
const BRING: Duration = Duration::from_millis(50);

/// What a slot waits for ([`Views::waits`]): a texture of the files is on its way to it, that is worth waiting for (nobody has in vain), and it is one
/// the title writes itself. Above these the slot counts what came to it.
const COMING: u8 = 1;
const WORTH: u8 = 2;
const WRITTEN: u8 = 4;
const CAME: u8 = 8;
const COUNTED: u8 = u8::MAX / CAME + 1;

/// A slot that shows a texture of the files' kind.
/// A view of a texture of ours nothing was done with yet: the slot shows nothing, in its turn `turn`.
struct Unborn {
    slot: u32,
    turn: u32,
    /// What the view was asked for with ([`Views::own`]).
    shape: [u32; 14],
    words: Option<[u32; 10]>,
    unordered: bool,
}

/// A persistent view of a structure for rays: its address, the turn of its slot, and which one the slot shows ([`Rays::shown`]).
#[derive(Clone, Copy)]
struct Structure {
    address: u64,
    turn: u32,
    shows: u64,
}

/// Discard replaced slots and find changed addresses in the same pass.
/// Leave publication to the writer that rechecks the slot under its lock.
fn changed_structures(all: &mut Map<u32, Structure>, there: impl Fn(u32, &Structure) -> bool, mut shown: impl FnMut(u64) -> u64) -> Vec<u32> {
    let mut changed = Vec::new();
    all.retain(|&slot, s| {
        if !there(slot, s) {
            return false;
        }
        if shown(s.address) != s.shows {
            changed.push(slot);
        }
        true
    });
    changed
}

struct Shown {
    slot: u32,
    says: Says,
    turn: u32,
}

const SMALL_SHOWS: usize = 8;
const DEMOTE_SHOWS: usize = 4;

enum ShowsRow {
    Small(Vec<Shown>),
    Many(Map<u32, Shown>),
}

impl ShowsRow {
    fn new(first: Shown) -> Self {
        Self::Small(vec![first])
    }

    fn insert(&mut self, shown: Shown) {
        match self {
            ShowsRow::Small(v) => {
                if let Some(existing) = v.iter_mut().find(|s| s.slot == shown.slot) {
                    *existing = shown;
                    return;
                }
                if v.len() >= SMALL_SHOWS {
                    let mut map = Map::with_capacity_and_hasher(v.len() + 4, Default::default());
                    for entry in v.drain(..) {
                        map.insert(entry.slot, entry);
                    }
                    map.insert(shown.slot, shown);
                    *self = ShowsRow::Many(map);
                } else {
                    v.push(shown);
                }
            }
            ShowsRow::Many(m) => {
                m.insert(shown.slot, shown);
            }
        }
    }

    fn remove_if(&mut self, slot: u32, turn: u32) -> bool {
        match self {
            ShowsRow::Small(v) => {
                if let Some(i) = v.iter().position(|s| s.slot == slot && s.turn == turn) {
                    v.swap_remove(i);
                }
                v.is_empty()
            }
            ShowsRow::Many(m) => {
                if m.get(&slot).is_some_and(|s| s.turn == turn) {
                    m.remove(&slot);
                }
                match m.len() {
                    0 => true,
                    1..=DEMOTE_SHOWS => {
                        *self = ShowsRow::Small(m.drain().map(|(_, s)| s).collect());
                        false
                    }
                    _ => false,
                }
            }
        }
    }

    fn into_vec(self) -> Vec<Shown> {
        match self {
            ShowsRow::Small(v) => v,
            ShowsRow::Many(m) => m.into_values().collect(),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        match self {
            ShowsRow::Small(v) => v.len(),
            ShowsRow::Many(m) => m.len(),
        }
    }
}

#[derive(Default)]
#[repr(align(64))]
struct ShowsShard(Mutex<Map<u64, ShowsRow>>);

#[derive(Default)]
#[repr(align(64))]
struct SlotOwnersShard(Mutex<Map<u32, (u64, u32)>>);

fn unlink_from_shard(by_what: &mut Map<u64, ShowsRow>, key: u64, slot: u32, turn: u32) {
    if let Some(row) = by_what.get_mut(&key)
        && row.remove_if(slot, turn)
    {
        by_what.remove(&key);
    }
}

fn insert_into_shard(by_what: &mut Map<u64, ShowsRow>, key: u64, shown: Shown) {
    match by_what.get_mut(&key) {
        Some(row) => row.insert(shown),
        None => {
            by_what.insert(key, ShowsRow::new(shown));
        }
    }
}

const _: () = assert!(SHARDS.is_power_of_two());

#[inline]
fn what_shard(what: u64) -> usize {
    (what.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> (64 - SHARDS.trailing_zeros())) as usize
}

/// Different recorders usually take different blocks of the ring. Keep their
/// counters on separate cache lines. Blocks can share a counter.
#[derive(Default)]
#[repr(align(64))]
struct DrawBuffers(AtomicU64);

#[derive(Default)]
pub(crate) struct Counts {
    pub(crate) records: AtomicU64,
    /// Buffers and transient views both exclude the fresh buffers counted in reused.
    buffers: AtomicU64,
    reused: [DrawBuffers; 16],
    constants: AtomicU64,
    ours: AtomicU64,
    files: AtomicU64,
    files_shown: AtomicU64,
    /// Views of textures of the files that have no memory yet. (The engine writes them anew when they do.)
    empty: AtomicU64,
    /// Waited for, for work that may be done only once ([`Views::bring`]): came, did not, microseconds in all, the longest.
    brought: AtomicU64,
    without: AtomicU64,
    bringing: AtomicU64,
    bringing_most: AtomicU64,
    samplers: AtomicU64,
    /// Records past the title's slots, and the highest number seen.
    beyond: AtomicU64,
    highest: AtomicU64,
    /// Typed views that begin between two texels of the buffer they lie in.
    between: AtomicU64,
    /// Views of one draw, and those of memory nobody had said a buffer lies in.
    transient: AtomicU64,
    loose: AtomicU64,
    /// Views written again because their buffer got other memory ([`Views::moved`]).
    moved: AtomicU64,
    /// Constants without a short address: programs that take them for raw bytes read nothing.
    long: AtomicU64,
    /// Constants that begin between two multiples of 256 bytes.
    off: AtomicU64,
    /// Places of ready tables the engine wrote, and those of them that hold a copy of another place's record.
    entries: AtomicU64,
    same: AtomicU64,
    /// Places that borrowed a view and got their own because the other place was written anew.
    given: AtomicU64,
    /// Textures of ours nobody held any more but a place that was given back, and their bytes.
    ended: AtomicU64,
    ended_bytes: AtomicU64,
    /// Records the emulation wrote because ours have no room for what the title said.
    no_room: AtomicU64,
    /// Constants copied to where programs can name them, their bytes, and of those looked at again the ones that had changed.
    copied: AtomicU64,
    // VODKA Continued, 2026-12-28. F9 samples successful constant copies.
    pub(super) copied_bytes: AtomicU64,
    changed: AtomicU64,
}

impl Counts {
    fn reuse(&self, slot: u32) {
        let block = slot.wrapping_sub(RING) / BLOCK;
        self.reused[block as usize % self.reused.len()].0.fetch_add(1, Relaxed);
    }

    pub(super) fn reused_buffers(&self) -> u64 {
        self.reused.iter().fold(0u64, |n, c| n.wrapping_add(c.0.load(Relaxed)))
    }

    /// Each reuse is both a buffer and a view for one draw. Sample it once for both totals.
    fn view_totals(&self) -> (u64, u64) {
        let reused = self.reused_buffers();
        (self.buffers.load(Relaxed).wrapping_add(reused), self.transient.load(Relaxed).wrapping_add(reused))
    }
}

/// A buffer decoded while resolving a single draw entry. Never stored in a table.
pub(super) struct DrawBuffer {
    view: BufferView,
    owner: Option<Name>,
}

/// Cache-line-isolated mutex shard for `Views::keeps` and `Views::shows`.
#[repr(align(64))]
struct Shard<T>(Mutex<T>);

impl<T: Default> Shard<T> {
    fn new() -> Self {
        Self(Mutex::new(T::default()))
    }
}

/// See the module.
pub(crate) struct Views {
    device: ID3D12Device,
    heaps: [OnceLock<Arc<Visible>>; RING_FRAMES],
    publication: Mutex<Publication>,
    /// The heap of each allocated ring block.
    owners: Box<[AtomicU8]>,
    plain: Heap,
    samplers: Heap,
    /// Formats the card reads buffers in, and those shaders write them in: a bit for each. (A view in another takes the card down.)
    texels: [u128; 2],
    /// The draws' tables (t252), the persistent records' words first.
    pub(crate) tables: Arc<Mapped>,
    /// Either a full short word with BYTES set or the mapped view state.
    details: Box<[AtomicU32]>,
    /// The card's address of the first byte of a slot's buffer view or constants (0: it shows none).
    va_of: Box<[AtomicU64]>,
    /// The last packed table word. It uniquely determines the plain word.
    told: Box<[AtomicU32]>,
    places: Places,
    shapes: Shapes,
    described: Samplers,
    /// The slots that show textures of the files' kind, indexed by object/address so `became_ours` is O(1).
    shows: Box<[ShowsShard]>,
    /// Sparse reverse index (`slot -> (key, turn)`) so reassigning or retiring a slot unlinks its old key immediately.
    show_owners: Box<[SlotOwnersShard]>,
    /// One bit per persistent slot marking whether `show_owners` has an entry, so non-file `turn()` calls skip locking.
    show_noted: Box<[AtomicU64]>,
    /// Views of textures of ours nothing was done with so far, by the object: their slots show nothing.
    unborn: Mutex<Map<usize, Vec<Unborn>>>,
    /// Persistent views of structures for rays, by their slots, and who knows what is built.
    structures: Mutex<Map<u32, Structure>>,
    rays: OnceLock<Arc<Rays>>,
    /// One snapshot per live heap. Zero for other views, UNCOPIED or a frame and ring slot for files.
    file_copies: Box<[[AtomicU64; RING_FRAMES]]>,
    /// Counts each slot's writes: what a thread brings for an older one is let go.
    turns: Box<[AtomicU32]>,
    /// Which slots wait for a texture of the files ([`COMING`]). Whoever writes one has [`Places::making`] of the slot.
    waits: Box<[AtomicU8]>,
    /// Lock-free bitset mirroring whether a persistent slot (`< TITLE`) currently holds a `Keep` entry in `keeps`.
    kept: Box<[AtomicU64]>,
    keeps: Box<[Shard<Map<u32, Keep>>]>,
    /// What was written over, until no list reads it.
    old: Mutex<VecDeque<(u64, Retired)>>,
    frame: AtomicU64,
    /// [`Views::let_go_of`].
    went: AtomicU64,
    pub(crate) blocks: Blocks,
    copies: Mutex<Copies>,
    /// The card's address of their memory, and the short one.
    copies_at: (u64, u64),
    pub(crate) space: Arc<Space>,
    pub(crate) textures: Arc<Textures>,
    /// Who has the textures of the game's files.
    pub(crate) files: Arc<Files>,
    /// Buffer views of memory nothing stood behind when they were written: the slot, its turn, and what the record says.
    bare: Mutex<Vec<(Instant, u32, u32, Says)>>,
    any_bare: AtomicBool,
    /// Views of the title's own memory where that may be another soon ([`Space::may_go`]): the bytes, the slot, its turn, and what the record says.
    loose: Mutex<Vec<([u64; 2], u32, u32, Says)>>,
    pub(crate) counts: Counts,
    nulls: Mutex<HashMap<String, u64>>,
}

const SHARDS: usize = 64;

impl Views {
    /// `tables`: the buffer the draws' tables are written to (t252), longer than [`WORDS`].
    pub(crate) fn new(
        device: &ID3D12Device,
        space: Arc<Space>,
        textures: Arc<Textures>,
        tables: Arc<Mapped>,
        files: Arc<Files>,
    ) -> Result<Arc<Views>, String> {
        let copies = space.near(COPIES)?;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        let v = Arc::new(Views {
            device: device.clone(),
            heaps: Default::default(),
            publication: Mutex::new(Publication::new()),
            owners: (0..(SLOTS - RING).div_ceil(BLOCK)).map(|_| AtomicU8::new(0)).collect(),
            plain: Heap::new(device, kind, SLOTS, false)?,
            samplers: Heap::new(device, D3D12_DESCRIPTOR_HEAP_TYPE_SAMPLER, SAMPLER_SLOTS, true)?,
            texels: texels(device),
            tables,
            details: (0..SLOTS).map(|_| AtomicU32::new(0)).collect(),
            va_of: (0..SLOTS).map(|_| AtomicU64::new(0)).collect(),
            told: (0..TITLE).map(|_| AtomicU32::new(0)).collect(),
            places: Places::new(TITLE),
            shapes: Shapes::new(SHAPES),
            described: Samplers::new(),
            shows: (0..SHARDS).map(|_| ShowsShard::default()).collect(),
            show_owners: (0..SHARDS).map(|_| SlotOwnersShard::default()).collect(),
            show_noted: (0..(TITLE as usize).div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            unborn: Mutex::default(),
            structures: Mutex::default(),
            rays: OnceLock::new(),
            file_copies: (0..TITLE).map(|_| Default::default()).collect(),
            turns: (0..TITLE).map(|_| AtomicU32::new(0)).collect(),
            waits: (0..TITLE).map(|_| AtomicU8::new(0)).collect(),
            kept: (0..TITLE.div_ceil(64)).map(|_| AtomicU64::new(0)).collect(),
            keeps: (0..SHARDS).map(|_| Shard::new()).collect(),
            old: Mutex::new(VecDeque::new()),
            frame: AtomicU64::new(0),
            went: AtomicU64::new(0),
            blocks: Blocks::new(u64::from((SLOTS - 1 - RING) / BLOCK)),
            copies_at: (copies.va, copies.short),
            copies: Mutex::new(Copies {
                memory: copies,
                free: Default::default(),
                next: 0,
                of: HashMap::new(),
                old: VecDeque::new(),
                look: Vec::new(),
            }),
            space,
            textures,
            files,
            bare: Mutex::new(Vec::new()),
            any_bare: AtomicBool::new(false),
            loose: Mutex::new(Vec::new()),
            counts: Counts::default(),
            nulls: Mutex::new(HashMap::new()),
        });
        let me: Weak<Self> = Arc::downgrade(&v);
        v.files.shown_by(me);
        let null = Self::null_desc(4);
        for slot in 0..RING {
            // SAFETY: the new CPU heap has no readers yet.
            unsafe { device.CreateShaderResourceView(None, Some(&null), v.plain.at(slot)) };
            if slot < TITLE {
                v.tell(slot);
            }
        }
        for s in 0..SAMPLER_SLOTS {
            v.sampler(s, &[0x15, 1, 1, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0x7f7f_ffff]);
        }
        let (window, at) = v.space.place_of_any(0).ok_or("the space has no first window")?;
        debug_assert_eq!(at, 0);
        v.raw(&v.plain, ARENA, window, 0, (ARENA_BYTES / 4) as u32);
        v.raw(&v.plain, SYSTEM, &v.tables.resource, 0, (v.tables.bytes / 4) as u32);
        v.create_heap(0)?;
        Ok(v)
    }

    /// The whole texture of the files that the title has a handle of, for a list that is recorded now.
    pub(crate) fn whole_file(&self, handle: u64) -> Option<FileTexture> {
        let t = self.files.now(handle, None, BRING)?;
        self.past(Keep::File(t.clone()));
        Some(t)
    }

    /// The same of a texture the title fills itself, by its memory. `known`: only one that was asked for before.
    pub(crate) fn whole_in_memory(&self, address: u64, shape: &[u32; 14], known: bool) -> Option<FileTexture> {
        self.whole_file(if known { self.files.known(address, shape) } else { self.files.plain(address, shape) }?)
    }

    /// Keeps something until no list reads it.
    fn past(&self, k: Keep) {
        let owner = match k {
            Keep::Ours(t, _) => Retired::Ours(t),
            Keep::File(t) => Retired::File { _place: t.into_place() },
            Keep::Pending(_) => return,
        };
        self.old.lock().unwrap_or_else(|e| e.into_inner()).push_back((self.frame.load(Relaxed), owner));
    }

    /// RR binds only draw-local views.
    pub(crate) fn card(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        self.ring(slot).card(slot)
    }
    pub(super) unsafe fn clear(&self, list: &ID3D12GraphicsCommandList7, slot: u32, resource: &ID3D12Resource) {
        unsafe { list.ClearUnorderedAccessViewFloat(self.card(slot), self.plain.at(slot), resource, &[0.0; 4], &[]) };
    }
    #[inline]
    pub(crate) fn sampler_card(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        self.samplers.card(slot)
    }
    /// A slot of the ring's block.
    #[inline]
    pub(crate) fn ring_slot(block: u64, n: u32) -> u32 {
        RING + block as u32 * BLOCK + n
    }

    /// A slot that shows nothing, for programs that read it as a view of this kind, or write to it. The kind has to be right: what a
    /// program finds in a view of another is not said in Direct3D.
    fn nothing(&self, slot: u32, unordered: bool, dimension: u32) {
        if !unordered {
            return self.null(slot, dimension.clamp(1, 10));
        }
        let mut w = [0u32; 10];
        (w[0], w[1]) = (28, dimension);
        match dimension {
            decode::BUFFER => (w[0], w[4], w[8]) = (39, 1, 1),
            3 | 5 | 8 => w[4] = 1,
            2 | 4 => {}
            _ => w[1] = 4,
        }
        self.write(slot, 0, 0, Some((0, 0)), |to| {
            // SAFETY: a view of nothing in our own heap.
            unsafe { self.device.CreateUnorderedAccessView(None, None, Some(&as_desc::<D3D12_UNORDERED_ACCESS_VIEW_DESC, 10>(&w)), to) };
        });
    }

    /// The same for programs that only read it.
    fn null_desc(dimension: u32) -> D3D12_SHADER_RESOURCE_VIEW_DESC {
        let mut w = [0u32; 10];
        (w[0], w[1], w[2]) = (28, dimension, D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING);
        match dimension {
            decode::BUFFER => (w[0], w[8]) = (39, 1),
            3 | 5 => (w[5], w[7]) = (1, 1),
            7 => w[5] = 1,
            10 => (w[5], w[7]) = (1, 1),
            _ => w[5] = 1,
        }
        as_desc(&w)
    }

    pub(crate) fn null(&self, slot: u32, dimension: u32) {
        let desc = Self::null_desc(dimension);
        self.write(slot, 0, 0, Some((0, 0)), |to| {
            // SAFETY: a view of nothing in our own heap.
            unsafe { self.device.CreateShaderResourceView(None, Some(&desc), to) };
        });
    }

    fn raw(&self, h: &Heap, slot: u32, buffer: &ID3D12Resource, first: u64, dwords: u32) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_R32_TYPELESS,
            ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                Buffer: D3D12_BUFFER_SRV { FirstElement: first, NumElements: dwords, StructureByteStride: 0, Flags: D3D12_BUFFER_SRV_FLAG_RAW },
            },
        };
        // SAFETY: a view of a live buffer in our own heap.
        unsafe { self.device.CreateShaderResourceView(buffer, Some(&desc), h.at(slot)) };
    }

    #[inline]
    fn is_kept(&self, slot: u32) -> bool {
        let word = (slot / 64) as usize;
        self.kept.get(word).is_some_and(|w| w.load(Acquire) & (1u64 << (slot & 63)) != 0)
    }

    #[inline]
    fn set_kept(&self, slot: u32, on: bool) {
        if let Some(w) = self.kept.get((slot / 64) as usize) {
            let bit = 1u64 << (slot & 63);
            if on {
                if w.load(Relaxed) & bit == 0 {
                    w.fetch_or(bit, Release);
                }
            } else if w.load(Relaxed) & bit != 0 {
                w.fetch_and(!bit, Release);
            }
        }
    }

    /// The address and shift the recorder uses for this slot, alongside the descriptor written by `write`.
    fn says(&self, slot: u32, va: u64, short: u32, shift: u32) {
        let at = slot as usize;
        debug_assert!(short == 0 || (short & BYTES != 0 && short & (3 << 28) == 0 && shift == 0));
        if self.va_of[at].load(Relaxed) != va {
            self.va_of[at].store(va, Relaxed);
        }
        debug_assert!(shift < STRIDE_BIT);
        let next = short | shift_state(shift) | shift;
        if self.details[at].load(Relaxed) != next {
            self.details[at].store(next, Release);
        }
        if slot < TITLE {
            self.tell(slot);
        }
    }

    /// Writes the words with which tables name the view of persistent place `place`. (Whoever does so has [`Places::making`] of it.)
    fn tell(&self, place: u32) {
        let of = self.of(place);
        let packed = self.word(of, true);
        if let Some(plain) = changed_plain(&self.told[place as usize], of, packed) {
            self.tables.put(place, plain);
            self.tables.put(place + TITLE, packed);
        }
    }

    /// The slot with the view of persistent place `place`: its own, or that of the record it holds a copy of.
    #[inline]
    pub(crate) fn of(&self, place: u32) -> u32 {
        self.places.of(place)
    }

    /// Slot `slot` has been written: whoever borrows it has the same words for it.
    fn tell_borrowers(&self, slot: u32) {
        for place in self.places.borrowers(slot) {
            let _making = self.places.making(place);
            self.tell(place);
        }
    }

    /// How many dwords behind a multiple of 16 bytes the bytes of a slot's raw view begin.
    #[inline]
    pub(crate) fn shift(&self, slot: u32) -> u32 {
        // A short address is below space::SHORT and stored in 16-byte units. Its shift bits are always zero.
        const { assert!(super::space::SHORT <= 1 << 32) };
        (self.details[slot as usize].load(Acquire) >> 28) & 3
    }

    /// The slot shows a structure for rays.
    fn traced(&self, slot: u32) -> bool {
        mapped_state(self.details[slot as usize].load(Acquire)) & TRACED_BIT != 0
    }

    /// The word that names the slot itself; `packed`: the program takes a raw view's shift from it.
    #[inline]
    pub(crate) fn slot_word(&self, slot: u32, packed: bool) -> u32 {
        if packed { slot | self.shift(slot) << 28 } else { slot }
    }
    /// The word a table has for the slot: a short address where its constants have one.
    #[inline]
    pub(crate) fn word(&self, slot: u32, packed: bool) -> u32 {
        table_word(slot, self.details[slot as usize].load(Acquire), packed)
    }
    /// Whether the slot's constants are named by a short address in tables.
    #[inline]
    pub(crate) fn is_short(&self, slot: u32) -> bool {
        self.details[slot as usize].load(Acquire) & BYTES != 0
    }
    /// The card's address of the first byte the title's view shows (0: it is no view of bytes).
    #[inline]
    pub(crate) fn va(&self, slot: u32) -> u64 {
        self.va_of[slot as usize].load(Relaxed)
    }
    /// Where the words of a ready table of the engine's that begins at a persistent record lie in the tables' buffer, in bytes.
    #[inline]
    pub(crate) fn table(first: u32, packed: bool) -> u64 {
        4 * (u64::from(first) + if packed { u64::from(TITLE) } else { 0 })
    }

    /// Writes a buffer view into a slot of either region. `false`: the card has no such view, the slot holds none.
    pub(crate) fn buffer(&self, slot: u32, v: &BufferView) -> bool {
        let Some((mut window, mut at, mut room, va)) = self.space.resolve_any(v.address) else {
            self.why_of("a buffer outside the title's space", || format!("slot {slot}: {v:?}"));
            self.nothing(slot, v.unordered, decode::BUFFER);
            return false;
        };
        let (format, element, raw) = match v.form {
            Form::Raw => (DXGI_FORMAT_R32_TYPELESS, 4, true),
            Form::Typed { format, texel } => (DXGI_FORMAT(format as i32), u64::from(texel), false),
        };
        if element == 12
            && at % 12 != 0
            && let Some(other) = self.space.on_twelve(v.address, 12 * u64::from(v.count))
        {
            (window, at, room) = other;
        }
        if at % element != 0 {
            self.counts.between.fetch_add(1, Relaxed);
            self.why(&format!("a view of format {} that begins {} bytes behind a texel of its window", format.0, at % element));
            self.nothing(slot, v.unordered, decode::BUFFER);
            return false;
        }
        if !raw && self.texels[usize::from(v.unordered)] >> format.0 & 1 == 0 {
            self.why_of("a buffer in a format the card does not have for them", || format!("slot {slot}: {v:?}"));
            self.nothing(slot, v.unordered, decode::BUFFER);
            return false;
        }
        let count = u64::from(v.count).min(room / element) as u32;
        self.write(slot, va + u64::from(v.shift), 0, Some((v.shift, v.stride)), |to| {
            // SAFETY: a view inside a live window, in our own heap.
            unsafe {
                if v.unordered {
                    let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                        Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_UAV {
                                FirstElement: at / element,
                                NumElements: count,
                                Flags: if raw { D3D12_BUFFER_UAV_FLAG_RAW } else { D3D12_BUFFER_UAV_FLAG_NONE },
                                ..Default::default()
                            },
                        },
                    };
                    self.device.CreateUnorderedAccessView(window, None, Some(&desc), to);
                } else {
                    let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                        Format: format,
                        ViewDimension: D3D12_SRV_DIMENSION_BUFFER,
                        Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                        Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                            Buffer: D3D12_BUFFER_SRV {
                                FirstElement: at / element,
                                NumElements: count,
                                StructureByteStride: 0,
                                Flags: if raw { D3D12_BUFFER_SRV_FLAG_RAW } else { D3D12_BUFFER_SRV_FLAG_NONE },
                            },
                        },
                    };
                    self.device.CreateShaderResourceView(window, Some(&desc), to);
                }
            }
        });
        true
    }

    fn constants(&self, slot: u32, address: u64, size: u32, says: &Says, last: bool) {
        let (mut va, mut short) = (0, 0);
        let mut desc = D3D12_CONSTANT_BUFFER_VIEW_DESC::default();
        // (The engine empties records of its pools with constants of nothing.)
        if address == 0 || size == 0 {
        } else if address % 16 == 0 && self.space.place_of_any(address).is_some() {
            self.stands(slot, address, u64::from(size), says, last);
            va = self.space.va(address);
            short = self.space.short(address, u64::from(size)).map_or(0, short_word);
            if short == 0 && self.space.backed(address, u64::from(size)) {
                match self.copy_constants(slot, address, size) {
                    Some(at) => (va, short) = (self.copies_at.0 + at, short_word(self.copies_at.1 + at)),
                    None => {
                        self.counts.long.fetch_add(1, Relaxed);
                        self.why("constants the programs cannot name");
                    }
                }
            }
            // A card of a PC takes constants from multiples of 256 bytes only. For those between them (in the game's files they begin on 16) the
            // recorder makes copies, where a program wants more than their short address.
            if va % 256 == 0 {
                desc = D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: va, SizeInBytes: size.min(65536).next_multiple_of(256) };
            } else {
                self.counts.off.fetch_add(1, Relaxed);
            }
        } else {
            self.why_of("constants where none can be", || format!("slot {slot}: {size} bytes at {address:#x}"));
        }
        self.write(slot, va, short, Some((0, 0)), |to| {
            // SAFETY: a view inside a live window (or of nothing), in our own heap.
            unsafe { self.device.CreateConstantBufferView(Some(&desc), to) };
        });
    }

    /// Copies constants out of the title's own memory, for as long as `slot` shows them: where the copy lies.
    fn copy_constants(&self, slot: u32, address: u64, size: u32) -> Option<u64> {
        let size = size.min(65536);
        let mut c = self.copies.lock().unwrap_or_else(|e| e.into_inner());
        let at = c.place(slot, size, self.frame.load(Relaxed))?;
        // SAFETY: a place of its own for this many bytes; the title's bytes are there, as their record says.
        unsafe {
            if !self.space.read(address, (c.memory.cpu + at as usize) as *mut u8, u64::from(size)) {
                return None;
            }
            if c.look.len() < LOOKS && self.space.pointer(address) == Some(address as *mut u8) {
                c.look.push((address, size, sum(address, size)));
            }
        }
        self.counts.copied.fetch_add(1, Relaxed);
        self.counts.copied_bytes.fetch_add(u64::from(size), Relaxed);
        Some(at)
    }

    /// Shows constants of ours in a slot of the ring.
    pub(crate) fn copied(&self, slot: u32, va: u64, size: u32) {
        let desc = D3D12_CONSTANT_BUFFER_VIEW_DESC { BufferLocation: va, SizeInBytes: size.min(65536).next_multiple_of(256) };
        self.write(slot, va, 0, Some((0, 0)), |to| {
            // SAFETY: a view of a buffer of ours that stays, in our own heap.
            unsafe { self.device.CreateConstantBufferView(Some(&desc), to) };
        });
    }

    fn back_draw(&self, address: u64, len: u64) {
        if !self.space.backed(address, len) {
            if let Err(why) = self.space.show(address, len, Wants::Always("a draw's view")) {
                self.why(&format!("memory that cannot be shown: {}", why.split(" at ").next().unwrap_or(&why)));
            }
        }
    }

    /// Sees to it that memory stands behind bytes a slot shows: the title's own where nobody says that a buffer lies there.
    fn stands(&self, slot: u32, address: u64, len: u64, says: &Says, last: bool) {
        if Self::of_ring(slot) {
            return self.back_draw(address, len);
        }
        if last && !self.space.backed(address, len) && pieces::end_at(address as usize).is_none() {
            // Not streamed memory: whoever puts a buffer there says so, if late, and the view shows its place already. (To be shown now, the page would
            // have to be opened by its address, while others write into it. See [`pieces`].)
            self.why_of("a view of streamed memory nobody has said anything about yet", || format!("slot {slot}: {len} bytes at {address:#x}"));
            return;
        }
        if last && !self.space.backed(address, len) {
            if let Err(why) = self.space.show(address, len, Wants::Perhaps) {
                self.why(&format!("memory that cannot be shown: {}", why.split(" at ").next().unwrap_or(&why)));
                return;
            }
        }
        if self.space.backed(address, len) {
            if self.space.may_go(address) {
                /// When there are so many, those that were written over since go.
                const MANY: usize = 1024;
                let mut loose = self.loose.lock().unwrap_or_else(|e| e.into_inner());
                if loose.len() >= MANY && loose.len().is_power_of_two() {
                    loose.retain(|(_, slot, turn, _)| self.turns[*slot as usize].load(Relaxed) == *turn);
                }
                loose.push(([address, len], slot, self.turns[slot as usize].load(Relaxed), says.clone()));
            }
        } else if !last {
            // (The engine writes a buffer's views before it says that it made it.)
            let turn = self.turns[slot as usize].load(Relaxed);
            self.bare.lock().unwrap_or_else(|e| e.into_inner()).push((Instant::now(), slot, turn, says.clone()));
            self.any_bare.store(true, Relaxed);
        }
    }

    pub(super) fn texture(&self, slot: u32, resource: &ID3D12Resource, words: Option<&[u32; 10]>, unordered: bool) {
        self.write(slot, 0, 0, Some((0, 0)), |to| {
            // SAFETY: a view of a live texture (the slot keeps it), in our own heap.
            unsafe {
                if unordered {
                    let d = words.map(as_desc::<D3D12_UNORDERED_ACCESS_VIEW_DESC, 10>);
                    self.device.CreateUnorderedAccessView(resource, None, d.as_ref().map(std::ptr::from_ref), to);
                } else {
                    let d = words.map(as_desc::<D3D12_SHADER_RESOURCE_VIEW_DESC, 10>);
                    self.device.CreateShaderResourceView(resource, d.as_ref().map(std::ptr::from_ref), to);
                }
            }
        });
    }

    /// Writes the title's sampler into its slot.
    fn sampler(&self, slot: u32, words: &[u32; 13]) {
        if slot < SAMPLER_SLOTS {
            // SAFETY: a sampler in our own heap.
            unsafe { self.device.CreateSampler(&as_desc::<D3D12_SAMPLER_DESC, 13>(words), self.samplers.at(slot)) };
        }
    }

    /// The slot shows something else from now on: what it showed goes when no list reads it. Its turn.
    fn turn(&self, slot: u32, keep: Option<Keep>) -> u32 {
        self.turn_slot(slot, keep, true)
    }

    fn turn_slot(&self, slot: u32, keep: Option<Keep>, unnote: bool) -> u32 {
        // (A draw's view is gone before any texture it can show.)
        if Self::of_ring(slot) {
            return 0;
        }
        if keep.is_none() && !self.is_kept(slot) {
            let turn = self.turns.get(slot as usize).map_or(0, |t| t.fetch_add(1, Relaxed) + 1);
            if let Some(w) = self.waits.get(slot as usize)
                && w.load(Relaxed) != 0
            {
                w.store(0, Release);
            }
            if unnote {
                self.unnote(slot);
            }
            return turn;
        }
        let mut shard = self.keeps[slot as usize % SHARDS].0.lock().unwrap_or_else(|e| e.into_inner());
        let turn = self.turns.get(slot as usize).map_or(0, |t| t.fetch_add(1, Relaxed) + 1);
        if let Some(w) = self.waits.get(slot as usize)
            && w.load(Relaxed) != 0
        {
            w.store(0, Release);
        }
        let before = match keep {
            Some(k) => {
                self.set_kept(slot, true);
                shard.insert(slot, k)
            }
            None => {
                let before = shard.remove(&slot);
                self.set_kept(slot, false);
                before
            }
        };
        drop(shard);
        if unnote {
            self.unnote(slot);
        }
        if let Some(k) = before {
            self.past(k);
        }
        turn
    }

    /// What the record at `record` says; `None`: nothing (one that was never written).
    ///
    /// # Safety
    /// `record` is a view record of the engine's, readable for 32 bytes, that nobody writes meanwhile.
    pub(crate) unsafe fn read(&self, record: u64) -> Option<Says> {
        // SAFETY: the caller's.
        records::read(&self.shapes, &unsafe { get::<Words>(record as usize) })
    }

    /// The address and size of the constants the record at `record` is of, if it is of constants.
    ///
    /// # Safety
    /// As [`Self::read`].
    #[inline]
    pub(crate) unsafe fn constants_at(record: u64) -> Option<(u64, u32)> {
        // SAFETY: the caller's.
        records::constants_of(&unsafe { get::<Words>(record as usize) })
    }

    /// The engine put a record into one of its ready tables: at `record`, which is its persistent place `place`.
    ///
    /// # Safety
    /// As [`Self::read`].
    pub(crate) unsafe fn entry(&self, place: u32, record: u64) {
        self.counts.entries.fetch_add(1, Relaxed);
        // SAFETY: the caller's.
        let w = unsafe { get::<Words>(record as usize) };
        if place < TITLE
            && let Some(lender) = records::origin(&w)
        {
            let making = self.places.making(place);
            if let Some(anew) = self.places.borrow(place, lender, records::sum(&w)) {
                self.counts.same.fetch_add(1, Relaxed);
                if anew {
                    if self.traced(place) || self.file_copies[place as usize][0].load(Acquire) != 0 {
                        self.stage_file(place, None, 4);
                    }
                    self.tell(place);
                    self.turn(place, None);
                    drop(making);
                    // (Its own slot shows nothing any more: neither to those that borrowed that.)
                    // SAFETY: the caller's.
                    unsafe { self.give_views(place, 0, record) };
                    let _making = self.places.making(place);
                    if self.places.of(place) != place {
                        self.turn(place, None);
                    }
                }
                return;
            }
        }
        // SAFETY: the caller's.
        unsafe { self.record(place, record) };
    }

    /// The engine wrote its persistent record `place`, at `record`, through its view function. A placed texture view has no resource
    /// object, so no `made` or `written` tells the books that the memory it covers may have been written again. A newly published view over
    /// a handle that was read before has the memory read again once.
    ///
    /// # Safety
    /// As [`Self::read`].
    pub(crate) unsafe fn published(&self, place: u32, record: u64) {
        // SAFETY: the caller's.
        let words = unsafe { get::<Words>(record as usize) };
        if place < TITLE
            && let Some((resource, address)) = records::placed_texture(&self.shapes, &words)
        {
            let address = self.space.title_address(address);
            if address != 0 && !files::is_handle(address) {
                self.files.refresh_plain(address, &resource);
            }
        }
        // SAFETY: the caller's.
        unsafe { self.record(place, record) };
    }

    /// The engine wrote its persistent record `place`, at `record`.
    ///
    /// # Safety
    /// As [`Self::read`].
    pub(crate) unsafe fn record(&self, place: u32, record: u64) {
        self.counts.records.fetch_add(1, Relaxed);
        if u64::from(place) > self.counts.highest.load(Relaxed) {
            self.counts.highest.fetch_max(u64::from(place), Relaxed);
        }
        if place >= TITLE {
            self.counts.beyond.fetch_add(1, Relaxed);
            return;
        }
        // SAFETY: the caller's.
        unsafe {
            self.give_views(place, records::sum(&get::<Words>(record as usize)), record);
            self.own_view(place, record);
        }
    }

    /// The own view of `place`, at `record`, is made from words with this sum from now on: places that hold others and borrowed it get their own.
    ///
    /// # Safety
    /// As [`Self::read`], for every record of the heap.
    unsafe fn give_views(&self, place: u32, sum: u64, record: u64) {
        for borrower in self.places.written(place, sum) {
            self.counts.given.fetch_add(1, Relaxed);
            // SAFETY: the caller's. (If the engine writes it just now, it says so afterwards, and the view is made again.)
            unsafe { self.own_view(borrower, record - 32 * u64::from(place) + 32 * u64::from(borrower)) };
        }
    }

    /// The engine gave back `place`, with its record at `record`, and no list reads it any more: what it showed is kept alive for it no longer.
    ///
    /// # Safety
    /// As [`Self::read`], for every record of the heap.
    pub(crate) unsafe fn given_back(&self, place: u32, record: u64) {
        // (Most show buffers, or a file's texture that is gone already.)
        if !self.is_kept(place) {
            return;
        }
        match self.keeps[place as usize % SHARDS].0.lock().unwrap_or_else(|e| e.into_inner()).get(&place) {
            None => return,
            Some(Keep::Ours(t, _)) if Arc::strong_count(t) == 1 => {
                self.counts.ended.fetch_add(1, Relaxed);
                self.counts.ended_bytes.fetch_add(t.bytes, Relaxed);
            }
            Some(_) => {}
        }
        // (A ready table with a copy of the record goes on showing what that says.)
        // SAFETY: the caller's.
        unsafe { self.give_views(place, 0, record) };
        let _making = self.places.making(place);
        self.turn(place, None);
        self.stage_file(place, None, 4);
    }

    /// These textures of ours (by their numbers) go now: what still shows one, a place whose record speaks of an object that is gone, shows nothing.
    /// (No list is begun that the card is not through with, and none begins until this returns.)
    pub(crate) fn let_go_of(&self, these: &HashSet<u32>) {
        // Copies of views that were made for a draw may show them too.
        self.went.fetch_add(1, Relaxed);
        let is = |k: &Keep| matches!(k, Keep::Ours(t, _) if these.contains(&t.id));
        let shard = |slot: u32| self.keeps[slot as usize % SHARDS].0.lock().unwrap_or_else(|e| e.into_inner());
        let slots: Vec<u32> = (0..SHARDS as u32).flat_map(|n| shard(n).iter().filter(|(_, k)| is(k)).map(|(&slot, _)| slot).collect::<Vec<_>>()).collect();
        for slot in slots {
            let _making = self.places.making(slot);
            // (Somebody may have written another view there meanwhile.)
            if shard(slot).get(&slot).is_some_and(is) {
                self.turn(slot, None);
                self.null(slot, 4);
            }
        }
        let gone: VecDeque<_> = {
            let mut old = self.old.lock().unwrap_or_else(|e| e.into_inner());
            let (gone, others) = old.drain(..).partition(|(_, k)| matches!(k, Retired::Ours(t) if these.contains(&t.id)));
            *old = others;
            gone
        };
        // (Released outside the lock.)
        drop(gone);
    }

    /// Reference counts to exclude targets still held between lists by a recorder.
    pub(super) fn persistent_refs(&self, ids: impl Iterator<Item = u32>) -> Map<u32, usize> {
        let mut counts: Map<_, _> = ids.map(|id| (id, 0)).collect();
        for shard in &self.keeps {
            for keep in shard.0.lock().unwrap_or_else(|e| e.into_inner()).values() {
                if let Keep::Ours(t, _) = keep && let Some(count) = counts.get_mut(&t.id) {
                    *count += 1;
                }
            }
        }
        counts
    }

    /// Adapted from relaymlg, Darner #1331 (GPL-3.0-or-later). Called inside Lists::still.
    /// Recheck each slot under its writer lock. Borrowers retain the same slot number.
    pub(super) fn took_places(&self, moved: &Map<u32, Arc<Tex>>) {
        if moved.is_empty() {
            return;
        }
        let replacement = |k: &Keep| match k {
            Keep::Ours(t, how) => moved.get(&t.id).map(|new| (new.clone(), *how)),
            Keep::File(_) | Keep::Pending(_) => None,
        };
        for shard in &self.keeps {
            let slots = shard.0.lock().unwrap_or_else(|e| e.into_inner()).iter()
                .filter_map(|(&slot, k)| matches!(k, Keep::Ours(t, _) if moved.contains_key(&t.id)).then_some(slot))
                .collect::<Vec<_>>();
            for slot in slots {
                let _making = self.places.making(slot);
                let shows = shard.0.lock().unwrap_or_else(|e| e.into_inner()).get(&slot).and_then(replacement);
                if let Some((tex, how)) = shows {
                    self.turn(slot, Some(Keep::Ours(tex.clone(), how)));
                    self.texture(slot, tex.viewed(how.unordered, how.plane), Some(&how.words), how.unordered);
                }
            }
        }
        self.went.fetch_add(1, Relaxed);
    }

    /// Writes the view the record of `place` speaks of, at `record`, into the place's own slot.
    ///
    /// # Safety
    /// As [`Self::read`].
    unsafe fn own_view(&self, place: u32, record: u64) {
        {
            let _making = self.places.making(place);
            self.places.own(place);
            // SAFETY: the caller's.
            match unsafe { self.read(record) } {
                Some(r) => self.describe(place, &r),
                None => {
                    self.turn(place, None);
                    self.null(place, 4);
                }
            }
        }
        self.tell_borrowers(place);
    }

    /// Writes what `r` describes into the slot (a file texture later).
    pub(crate) fn describe(&self, slot: u32, r: &Says) {
        self.describe_with(slot, r, false);
    }

    fn describe_with(&self, slot: u32, r: &Says, last: bool) {
        // (In a draw's own tables a structure is named by its address, and nothing shows it.)
        if slot < TITLE && let Some(address) = r.structure() {
            return self.structure(slot, address);
        }
        match r {
            Says::Constant { address, size } => {
                self.counts.constants.fetch_add(1, Relaxed);
                self.turn(slot, None);
                self.constants(slot, self.space.title_address(*address), *size, r, last);
            }
            Says::Shader { resource, desc } | Says::Unordered { resource, desc } => {
                let unordered = matches!(r, Says::Unordered { .. });
                match resource.what() {
                    Some(What::Buffer { address, bytes }) => {
                        self.turn(slot, None);
                        // (No description: the whole buffer, raw.)
                        let words = desc.unwrap_or_else(|| whole_buffer(bytes, unordered));
                        self.described_buffer(slot, &words, unordered, address, r, last);
                    }
                    Some(What::Texture { desc: shape, .. }) if Shape::of(&shape).drawn() || unordered => {
                        self.own(slot, resource.object, &shape, desc.as_ref(), unordered);
                    }
                    Some(What::Texture { desc: shape, address }) => {
                        // (Said first: whoever makes the texture ours looks for it after that.)
                        self.note(slot, resource.object as u64, r);
                        if let Some(tex) = self.textures.get(resource.object) {
                            self.own_with(slot, resource.object, &shape, desc.as_ref(), false, Some(tex));
                        } else if files::is_handle(address) {
                            self.streamed(slot, address, &shape, desc.as_ref());
                        } else {
                            self.in_memory(slot, address, &shape, desc.as_ref());
                        }
                    }
                    None => {
                        self.turn(slot, None);
                        // (Without an object it is one of the engine's views of nothing.)
                        if resource.object != 0 {
                            self.why_of("a view of an object that is gone", || format!("slot {slot}: {:#x} as {desc:?}", resource.object));
                        }
                        self.nothing(slot, unordered, desc.map_or(4, |d| d[1]));
                    }
                }
            }
            Says::Placed { unordered, resource, desc } => {
                let address = self.space.title_address(u64::from(desc[10]) | u64::from(desc[11]) << 32);
                let words: [u32; 10] = desc[..10].try_into().expect("ten");
                if resource[0] == D3D12_RESOURCE_DIMENSION_BUFFER.0 as u32 {
                    self.turn(slot, None);
                    self.described_buffer(slot, &words, *unordered, address, r, last);
                } else if let Some(object) = self.textures.target_at(address)
                    && let Some(What::Texture { desc: shape, .. }) = resources::what(object)
                {
                    self.own(slot, object, &shape, Some(&words), *unordered);
                } else if *unordered {
                    self.turn(slot, None);
                    self.why("a texture shaders write in memory without an object");
                    self.nothing(slot, true, words[1]);
                } else if address == 0 {
                    self.turn(slot, None);
                    self.counts.empty.fetch_add(1, Relaxed);
                    self.null(slot, words[1].clamp(2, 10));
                } else {
                    self.note(slot, address, r);
                    match self.textures.copied_at(address).map(|o| (o, resources::what(o))) {
                        Some((object, Some(What::Texture { desc: shape, .. }))) => self.own(slot, object, &shape, Some(&words), false),
                        _ if files::is_handle(address) => self.streamed(slot, address, resource, Some(&words)),
                        _ => self.in_memory(slot, address, resource, Some(&words)),
                    }
                }
            }
        }
    }

    /// Who knows which structures for rays are built.
    pub(crate) fn of_rays(&self, rays: Arc<Rays>) {
        let _ = self.rays.set(rays);
    }

    fn structures(&self) -> MutexGuard<'_, Map<u32, Structure>> {
        self.structures.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Persistent place `slot` is a view of the structure for rays at `address`: for programs that find the number of the slot in the game's data
    /// (a light's own structure). All others are bound the structure itself.
    fn structure(&self, slot: u32, address: u64) {
        let turn = self.turn(slot, None);
        let Some(rays) = self.rays.get() else { return self.null(slot, 4) };
        let shows = rays.shown(address);
        self.structures().insert(slot, Structure { address, turn, shows });
        self.trace(slot, shows);
    }

    /// Writes a view of the structure at `at`, which is there, into the slot.
    fn trace(&self, slot: u32, at: u64) {
        let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: DXGI_FORMAT_UNKNOWN,
            ViewDimension: D3D12_SRV_DIMENSION_RAYTRACING_ACCELERATION_STRUCTURE,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                RaytracingAccelerationStructure: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_SRV { Location: at },
            },
        };
        self.write(slot, 0, 0, Some((TRACED, 0)), |to| {
            // SAFETY: a view of a structure of ours, by its address alone, in our own heap.
            unsafe { self.device.CreateShaderResourceView(None, Some(&desc), to) };
        });
    }

    /// Structures were built, or given back: the views of them that were written before lead there, or to nothing.
    pub(crate) fn show_structures(&self) {
        let Some(rays) = self.rays.get() else { return };
        let there = |slot: u32, s: &Structure| self.turns[slot as usize].load(Relaxed) == s.turn;
        let others = changed_structures(&mut self.structures(), there, |address| rays.shown(address));
        for slot in others {
            let _making = self.places.making(slot);
            let shows = {
                let mut all = self.structures();
                // (Somebody may have written another view there meanwhile.)
                let Some(s) = all.get_mut(&slot).filter(|s| there(slot, s)) else { continue };
                s.shows = rays.shown(s.address);
                s.shows
            };
            self.trace(slot, shows);
        }
    }

    /// The slot's next turn shows `what`, a texture of the files' kind.
    fn note(&self, slot: u32, what: u64, says: &Says) {
        if !Self::of_ring(slot) && what != 0 {
            let turn = self.turns[slot as usize].load(Relaxed).wrapping_add(1);
            let shown = Shown { slot, says: says.clone(), turn };
            let old = {
                let mut owners = self.show_owners[slot as usize % SHARDS].0.lock().unwrap_or_else(|e| e.into_inner());
                let prev = owners.insert(slot, (what, turn));
                self.show_noted[(slot as usize) >> 6].fetch_or(1u64 << (slot & 63), Release);
                prev
            };
            let new_shard = what_shard(what);
            if let Some((prev_key, prev_turn)) = old.filter(|&(key, _)| key != what) {
                let old_shard = what_shard(prev_key);
                if old_shard == new_shard {
                    let mut shard = self.shows[new_shard].0.lock().unwrap_or_else(|e| e.into_inner());
                    unlink_from_shard(&mut shard, prev_key, slot, prev_turn);
                    insert_into_shard(&mut shard, what, shown);
                    return;
                }
                let mut shard = self.shows[old_shard].0.lock().unwrap_or_else(|e| e.into_inner());
                unlink_from_shard(&mut shard, prev_key, slot, prev_turn);
            }
            let mut shard = self.shows[new_shard].0.lock().unwrap_or_else(|e| e.into_inner());
            insert_into_shard(&mut shard, what, shown);
        }
    }

    /// Removes `slot`'s reverse link and unlinks it from its previous key when transitioning to a non-file view.
    fn unnote(&self, slot: u32) {
        let word = (slot as usize) >> 6;
        let bit = 1u64 << (slot & 63);
        if self.show_noted[word].load(Acquire) & bit == 0 {
            return;
        }
        let old = {
            let mut owners = self.show_owners[slot as usize % SHARDS].0.lock().unwrap_or_else(|e| e.into_inner());
            let old = owners.remove(&slot);
            self.show_noted[word].fetch_and(!bit, Release);
            old
        };
        if let Some((key, turn)) = old {
            let mut shard = self.shows[what_shard(key)].0.lock().unwrap_or_else(|e| e.into_inner());
            unlink_from_shard(&mut shard, key, slot, turn);
        }
    }

    /// Clears `slot`'s reverse link only if it still points to `(key, turn)`.
    fn unnote_if(&self, slot: u32, key: u64, turn: u32) {
        let word = (slot as usize) >> 6;
        let bit = 1u64 << (slot & 63);
        if self.show_noted[word].load(Acquire) & bit == 0 {
            return;
        }
        let mut owners = self.show_owners[slot as usize % SHARDS].0.lock().unwrap_or_else(|e| e.into_inner());
        if owners.get(&slot) == Some(&(key, turn)) {
            owners.remove(&slot);
            self.show_noted[word].fetch_and(!bit, Release);
        }
    }

    /// A texture of the files' kind is ours from now on: the slots that show it are written anew. How many there were.
    pub(crate) fn became_ours(&self, object: usize, address: u64) -> usize {
        let keys = [object as u64, address];
        let mut n = 0;
        for (idx, &key) in keys.iter().enumerate() {
            if key == 0 || (idx == 1 && key == keys[0]) {
                continue;
            }
            let Some(row) = self.shows[what_shard(key)].0.lock().unwrap_or_else(|e| e.into_inner()).remove(&key) else {
                continue;
            };
            for s in row.into_vec() {
                self.unnote_if(s.slot, key, s.turn);
                if s.turn.wrapping_sub(self.turns[s.slot as usize].load(Relaxed)) >= 1 << 31 {
                    continue;
                }
                let mut updated = false;
                {
                    let _making = self.places.making(s.slot);
                    if s.turn.wrapping_sub(self.turns[s.slot as usize].load(Relaxed)) < 1 << 31 {
                        self.describe(s.slot, &s.says);
                        updated = true;
                    }
                }
                if updated {
                    n += 1;
                    self.tell_borrowers(s.slot);
                }
            }
        }
        n
    }

    /// Something is done with the texture of an object for the first time: the slots that were to show it do from now on.
    pub(crate) fn born(&self, object: usize) {
        let Some(all) = self.unborn().remove(&object) else { return };
        for v in all {
            {
                let _making = self.places.making(v.slot);
                if self.turns[v.slot as usize].load(Relaxed) != v.turn {
                    continue;
                }
                self.own(v.slot, object, &v.shape, v.words.as_ref(), v.unordered);
            }
            self.tell_borrowers(v.slot);
        }
    }

    fn unborn(&self) -> MutexGuard<'_, Map<usize, Vec<Unborn>>> {
        self.unborn.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The engine wrote a view for one draw at `record`: into `slot` of the ring. `false`: the slot shows nothing.
    ///
    /// # Safety
    /// As [`Self::record`].
    pub(crate) unsafe fn transient(&self, slot: u32, record: u64) -> bool {
        self.counts.transient.fetch_add(1, Relaxed);
        // SAFETY: the caller's.
        match unsafe { self.read(record) } {
            Some(r) => {
                self.describe(slot, &r);
                true
            }
            None => {
                self.null(slot, 4);
                false
            }
        }
    }

    /// Consume the buffer just decoded for this ring slot. A retired object
    /// needs the usual record path, including its diagnostics.
    ///
    /// # Safety
    /// The owner slot, if any, must still be readable as in `raw_bytes`.
    pub(super) unsafe fn draw_buffer(&self, slot: u32, decoded: DrawBuffer) -> bool {
        debug_assert!(Self::of_ring(slot));
        if let Some(owner) = decoded.owner
            && !matches!(owner.what(), Some(What::Buffer { .. }))
        {
            return false;
        }
        let v = decoded.view;
        self.counts.reuse(slot);
        self.back_draw(v.address, v.own_bytes());
        self.buffer(slot, &v);
        true
    }

    /// The raw bytes for a draw, from the same record snapshot used to check for constants.
    /// Offer a reusable shader buffer (including typed views) to the immediate caller.
    ///
    /// # Safety
    /// The record must come from the engine. Any nonzero object address
    /// it names must still point to a readable engine object slot.
    pub(super) unsafe fn raw_bytes(&self, record: &Words, decoded: impl FnOnce(DrawBuffer)) -> Option<(u64, u64)> {
        let (words, memory, owner) = match records::read(&self.shapes, record)? {
            Says::Shader { resource, desc } => match resource.what()? {
                What::Buffer { address, bytes } => (desc.unwrap_or_else(|| whole_buffer(bytes, false)), address, Some(resource)),
                What::Texture { .. } => return None,
            },
            Says::Placed { unordered: false, resource, desc } if resource[0] == D3D12_RESOURCE_DIMENSION_BUFFER.0 as u32 => {
                (desc[..10].try_into().expect("ten"), u64::from(desc[10]) | u64::from(desc[11]) << 32, None)
            }
            _ => return None,
        };
        let address = self.space.title_address(memory);
        let v = decode::buffer(&words, false, address).ok()?;
        // Placed descriptors translate the address too. Object descriptors
        // use the original address, so keep their old path if it differs.
        if owner.is_none() || address == memory {
            decoded(DrawBuffer { view: v, owner });
        }
        (v.form == Form::Raw).then(|| (v.address + u64::from(v.shift), v.bytes() - u64::from(v.shift)))
    }

    /// The bytes a view shows, whatever its kind and format: their address and number. None of a texture.
    ///
    /// # Safety
    /// As [`Self::record`].
    pub(crate) unsafe fn bytes_shown(&self, record: u64) -> Option<(u64, u64)> {
        // SAFETY: the caller's.
        let (words, memory, unordered) = match unsafe { self.read(record) }? {
            Says::Constant { address, size } => return Some((self.space.title_address(address), size.into())),
            Says::Shader { resource, desc } => (desc, resource, false),
            Says::Unordered { resource, desc } => (desc, resource, true),
            Says::Placed { unordered, resource, desc } if resource[0] == D3D12_RESOURCE_DIMENSION_BUFFER.0 as u32 => {
                let memory = self.space.title_address(u64::from(desc[10]) | u64::from(desc[11]) << 32);
                let v = decode::buffer(&desc[..10].try_into().expect("ten"), unordered, memory).ok()?;
                return Some((v.address, v.own_bytes()));
            }
            _ => return None,
        };
        let What::Buffer { address, bytes } = memory.what()? else { return None };
        let v = decode::buffer(&words.unwrap_or_else(|| whole_buffer(bytes, unordered)), unordered, self.space.title_address(address)).ok()?;
        Some((v.address, v.own_bytes()))
    }

    /// The texture a slot's view really shows, for people. (A slot of the ring does not say.)
    pub(crate) fn shown(&self, slot: u32) -> Option<String> {
        if Self::of_ring(slot) || !self.is_kept(slot) {
            return None;
        }
        let shard = self.keeps[slot as usize % SHARDS].0.lock().unwrap_or_else(|e| e.into_inner());
        shard.get(&slot).and_then(|k| match k {
            Keep::Ours(t, _) => Some(format!("tex{}", t.id)),
            Keep::File(t) => Some(super::listing::file(t)),
            Keep::Pending(_) => None,
        })
    }

    /// The view at `record` as a program that moves 16-bit halves of it is shown it: a buffer view in a 16-bit float or signed format in
    /// the unsigned one of the same layout, in `slot` of the ring. `false`: it is no such view, its own slot serves.
    ///
    /// # Safety
    /// As [`Self::record`].
    pub(crate) unsafe fn twin(&self, slot: u32, record: u64) -> bool {
        // SAFETY: the caller's.
        let Some(mut r) = (unsafe { self.read(record) }) else { return false };
        let words = match &mut r {
            Says::Shader { desc: Some(d), .. } | Says::Unordered { desc: Some(d), .. } => &mut d[..],
            Says::Placed { desc, .. } => &mut desc[..],
            _ => return false,
        };
        let Some(unsigned) = unsigned_twin(words[0]).filter(|_| words[1] == decode::BUFFER) else { return false };
        words[0] = unsigned;
        self.describe(slot, &r);
        true
    }

    /// Whether the slot is one of the ring's.
    #[inline]
    fn of_ring(slot: u32) -> bool {
        slot >= TITLE
    }

    /// Changes whenever textures went from under the views.
    pub(crate) fn went(&self) -> u64 {
        self.went.load(Relaxed)
    }

    /// The number of the frame.
    pub(crate) fn now(&self) -> u64 {
        self.frame.load(Acquire)
    }

    /// Buffer views whose memory nobody has said anything about since they were written show the title's own memory from now on.
    pub(crate) fn settle(&self) {
        if !self.any_bare.swap(false, Relaxed) {
            return;
        }
        let bare = {
            let mut bare = self.bare.lock().unwrap_or_else(|e| e.into_inner());
            // (The buffer of the newest ones may be about to be announced.)
            let (old, new): (Vec<_>, Vec<_>) = bare.drain(..).partition(|b| b.0.elapsed() >= ANNOUNCED);
            if !new.is_empty() {
                self.any_bare.store(true, Relaxed);
            }
            *bare = new;
            old
        };
        for (_, slot, turn, says) in bare {
            {
                let _making = self.places.making(slot);
                if self.turns[slot as usize].load(Relaxed) != turn {
                    continue;
                }
                self.counts.loose.fetch_add(1, Relaxed);
                self.describe_with(slot, &says, true);
            }
            self.tell_borrowers(slot);
        }
    }

    /// A buffer has got memory of the card's where the title's own was shown ([`Space::hold`]): its views, which were written before the engine said
    /// that it made it, are written again.
    pub(crate) fn moved(&self, address: u64, len: u64) {
        let of: Vec<_> = {
            let mut loose = self.loose.lock().unwrap_or_else(|e| e.into_inner());
            loose.extract_if(.., |([at, bytes], ..)| *at < address + len && address < *at + (*bytes).max(1)).collect()
        };
        for (_, slot, turn, says) in of {
            {
                let _making = self.places.making(slot);
                if self.turns[slot as usize].load(Relaxed) != turn {
                    continue;
                }
                self.counts.moved.fetch_add(1, Relaxed);
                self.describe_with(slot, &says, false);
            }
            self.tell_borrowers(slot);
        }
    }

    fn described_buffer(&self, slot: u32, words: &[u32; 10], unordered: bool, memory: u64, says: &Says, last: bool) {
        self.counts.buffers.fetch_add(1, Relaxed);
        match decode::buffer(words, unordered, memory) {
            Ok(v) => {
                self.stands(slot, v.address, v.own_bytes(), says, last);
                self.buffer(slot, &v);
            }
            Err(why) => {
                if why != Why::Empty {
                    self.why(&format!("a buffer view: {why:?}, format {}", words[0]));
                }
                self.nothing(slot, unordered, decode::BUFFER);
            }
        }
    }

    /// A view of a texture the game draws into.
    pub(super) fn own(&self, slot: u32, object: usize, shape: &[u32; 14], words: Option<&[u32; 10]>, unordered: bool) {
        self.own_with(slot, object, shape, words, unordered, None);
    }

    fn own_with(&self, slot: u32, object: usize, shape: &[u32; 14], words: Option<&[u32; 10]>, unordered: bool, found: Option<Arc<Tex>>) {
        self.counts.ours.fetch_add(1, Relaxed);
        let mut tex = match found {
            Some(t) => self.textures.check_fitting(object, t, shape),
            None => self.textures.fitting(object, shape),
        };
        if tex.is_none() {
            let nothing = || self.nothing(slot, unordered, words.map_or(4, |w| w[1].clamp(2, 10)));
            if !Self::of_ring(slot) {
                let turn = self.turn(slot, None);
                nothing();
                let mut unborn = self.unborn();
                // (Whoever makes it now puts it into the books first and looks here after that.)
                tex = self.textures.fitting(object, shape);
                if tex.is_none() {
                    let its = unborn.entry(object).or_default();
                    if its.len() > 64 {
                        its.retain(|v| self.turns[v.slot as usize].load(Relaxed) == v.turn);
                    }
                    its.push(Unborn { slot, turn, shape: *shape, words: words.copied(), unordered });
                    return;
                }
            } else if unordered {
                // (The draw this view is for writes it.)
                tex = self.textures.of(object, shape);
            } else {
                return nothing();
            }
        }
        match tex.as_ref().and_then(|t| t.view(words, unordered)) {
            Some((words, part)) => {
                let tex = tex.expect("it has a view");
                self.turn(slot, Some(Keep::Ours(tex.clone(), How { words, plane: part.plane, unordered })));
                self.texture(slot, tex.viewed(unordered, part.plane), Some(&words), unordered);
            }
            None => {
                self.turn(slot, None);
                self.why(&format!(
                    "a view the texture does not have: unordered {unordered}, words {:?} of {:?}",
                    words.map(|w| &w[..6]),
                    tex.map(|t| (t.title, t.format))
                ));
                self.nothing(slot, unordered, words.map_or(4, |w| w[1].clamp(2, 10)));
            }
        }
    }

    /// A view of a texture the title streams or loads, by its handle: what there is of it now, and what comes. (Whoever writes a persistent slot has
    /// [`Places::making`] of it, and whoever brings a texture waits for that.)
    fn streamed(&self, slot: u32, handle: u64, shape: &[u32; 14], words: Option<&[u32; 10]>) {
        self.counts.files.fetch_add(1, Relaxed);
        let shape = Shape::of(shape);
        let dimension = words.map_or_else(|| shape.view_dimension(), |w| w[1].clamp(2, 10));
        let no_view = || self.why_of("a view the file's texture does not have", || format!("slot {slot}: {words:?} of {handle:#x}"));
        if Self::of_ring(slot) {
            match self.files.now(handle, words, BRING) {
                Some(t) => {
                    self.texture(slot, t.resource(), Some(&t.words), false);
                    self.past(Keep::File(t));
                }
                None => {
                    no_view();
                    self.null(slot, dimension);
                }
            }
            return;
        }
        let turn = self.turns[slot as usize].fetch_add(1, Relaxed) + 1;
        self.waits[slot as usize].fetch_and(!WRITTEN, Release);
        let now = self.files.view(handle, slot, turn, words);
        if matches!(now, Seen::Here { what: None, .. }) {
            no_view();
        }
        let format = words.map_or(0, |w| w[0]);
        let format = decode::pc_format(if format == 0 { shape.format } else { format });
        self.see(slot, now, Some((format, dimension)));
    }

    /// A new record names its format and dimension. An arrival keeps the registered view's dimension.
    fn see(&self, slot: u32, now: Seen, requested: Option<(u32, u32)>) {
        let keep = self.keeps[slot as usize % SHARDS].0.lock().unwrap_or_else(|e| e.into_inner());
        let current = keep.get(&slot);
        let (what, coming) = match now {
            Seen::Here { what, coming } => (what, coming),
            Seen::Coming => {
                // A compatible coarse mip can stand in for the finer levels.
                if requested.is_none() || matches!(current, Some(Keep::File(t)) if requested == Some((t.words[0], t.words[1]))) {
                    return self.waits_for(slot, true);
                }
                (None, true)
            }
            Seen::Nothing => (None, false),
        };
        let dimension = match (requested, current) {
            (Some((_, d)), _) => d,
            (_, Some(Keep::Pending(d))) => *d,
            (_, Some(Keep::File(t))) => t.words[1],
            _ => 4,
        };
        let same = match (current, &what) {
            (Some(Keep::File(old)), Some(new)) => old.same_view(new),
            (Some(Keep::Pending(d)), None) => *d == dimension,
            _ => false,
        };
        drop(keep);
        // Places::making still protects this slot. Even an unchanged view completes a wait.
        if !same {
            self.show(slot, what, dimension);
        }
        self.waits_for(slot, coming);
    }

    /// Something came to the slot: whether it waits for more.
    fn waits_for(&self, slot: u32, coming: bool) {
        let waits = &self.waits[slot as usize];
        let w = waits.load(Relaxed);
        let came = (w / CAME + 1) % COUNTED * CAME;
        waits.store(came | if coming { COMING | WORTH | w & WRITTEN } else { 0 }, Release);
    }

    /// A view of a texture the title fills itself, in memory of its own.
    fn in_memory(&self, slot: u32, address: u64, shape: &[u32; 14], words: Option<&[u32; 10]>) {
        match self.files.plain(address, shape) {
            Some(handle) => self.streamed(slot, handle, shape, words),
            None => {
                // Keep the note just recorded by `describe_with` so a later `became_ours` still finds this slot.
                self.turn_slot(slot, None, false);
                self.why_of("a texture in the title's memory that nobody can lay out", || format!("slot {slot}: {address:#x}, {shape:x?}"));
                self.null(slot, words.map_or(4, |w| w[1].clamp(2, 10)));
            }
        }
    }

    /// Uploads and releases can race any list. Leave fixed indices alone
    /// until a free heap takes the next snapshot, including for typed nulls.
    fn stage_file(&self, slot: u32, what: Option<&FileTexture>, dimension: u32) {
        for copy in &self.file_copies[slot as usize] {
            copy.store(UNCOPIED, Release);
        }
        let desc = what.map_or_else(|| Self::null_desc(dimension), |t| as_desc(&t.words));
        self.write(slot, 0, 0, None, |to| {
            // SAFETY: a live texture or a typed null in the CPU heap.
            unsafe { self.device.CreateShaderResourceView(what.map(FileTexture::resource), Some(&desc), to) };
        });
    }

    /// A slot shows this texture of the files from now on (`None`: nothing).
    fn show(&self, slot: u32, what: Option<FileTexture>, dimension: u32) {
        self.stage_file(slot, what.as_ref(), dimension);
        let before = {
            let mut shard = self.keeps[slot as usize % SHARDS].0.lock().unwrap_or_else(|e| e.into_inner());
            self.set_kept(slot, true);
            shard.insert(slot, what.map_or(Keep::Pending(dimension), Keep::File))
        };
        if let Some(k) = before {
            self.past(k);
        }
    }

    /// Whether the slot waits for a texture of the files that is worth waiting for ([`Self::bring`]).
    #[inline]
    pub(crate) fn is_coming(&self, slot: u32) -> bool {
        self.waits.get(slot as usize).is_some_and(|w| w.load(Acquire) & WORTH != 0)
    }

    /// The view in `slot` is about to be read by work the engine may do only once: it copies a tile of a map out of a texture it has just loaded, and
    /// lets go of that one. (On the console the bytes are there by then; here they go to the card first.) So a texture whose bytes are on their way
    /// is waited for, up to [`BRING`] and by one alone; one that is not there at all is not.
    pub(crate) fn bring(&self, slot: u32) {
        let began = Instant::now();
        let waits = &self.waits[slot as usize];
        let first = waits.load(Acquire) / CAME;
        // (One the title writes itself may be written faster than it is brought. The next to come may have been read before the last write, the one
        // behind it was not: nobody waits for a third.)
        let there = |w: u8| w & COMING == 0 || w & WRITTEN != 0 && (w / CAME + COUNTED - first) % COUNTED >= 2;
        self.files.first(slot);
        let came = self.files.wait(BRING, || there(waits.load(Acquire)));
        let took = began.elapsed().as_micros() as u64;
        let c = &self.counts;
        let n = if came { &c.brought } else { &c.without }.fetch_add(1, Relaxed);
        c.bringing.fetch_add(took, Relaxed);
        c.bringing_most.fetch_max(took, Relaxed);
        slow::spent(On::Textures, began.elapsed());
        if !came {
            let w = waits.fetch_and(!WORTH, Release);
            if n < 12 {
                tracing::info!("PC renderer: slot {slot} ({w:#x}) was waited for in vain: {}", self.files.said_of(slot));
            }
        }
    }

    /// The engine wrote sampler `slot`.
    ///
    /// # Safety
    /// `record` is a sampler record of the engine's heap, readable for 16 bytes.
    pub(crate) unsafe fn sampler_record(&self, slot: u32, record: u64) {
        self.counts.samplers.fetch_add(1, Relaxed);
        // SAFETY: the caller's.
        match self.described.read(&unsafe { get::<samplers::Record>(record as usize) }) {
            Some(words) if slot < SAMPLERS => self.sampler(slot, words),
            _ => self.why("a sampler record that is none"),
        }
    }

    /// Copies views into a row of the ring that programs see.
    #[inline]
    pub(crate) fn copy(&self, to: u32, from: u32, count: u32) {
        self.copy_to(&self.ring(to).heap, to, from, count);
    }

    /// Each frame owns a different heap. A ring slot on another heap is unrelated.
    #[inline]
    pub(super) fn current_file_slot(&self, slot: u32, frame: u64) -> Option<u32> {
        let Some(copies) = self.file_copies.get(slot as usize) else { return Some(slot) };
        match copies[frame as usize % RING_FRAMES].load(Acquire) {
            0 => Some(slot),
            UNCOPIED => None,
            n if n >> 32 == frame => Some(n as u32),
            _ => None,
        }
    }

    pub(super) fn file_slot(&self, slot: u32, frame: u64, allocate: impl FnOnce() -> Option<u32>) -> Option<u32> {
        if let Some(found) = self.current_file_slot(slot, frame) {
            return Some(found);
        }
        let _making = self.places.making(slot);
        if let Some(found) = self.current_file_slot(slot, frame) {
            return Some(found);
        }
        let to = allocate()?;
        self.write(to, 0, 0, Some((0, 0)), |dest| {
            // SAFETY: disjoint slots. A longer run may need the same descriptor in the CPU heap.
            unsafe { self.device.CopyDescriptorsSimple(1, dest, self.plain.at(slot), D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
        });
        self.file_copies[slot as usize][frame as usize % RING_FRAMES].store(frame << 32 | u64::from(to), Release);
        Some(to)
    }

    /// The recorder already bound contiguous runs in place. Batch the remaining copies.
    // Keep the range arrays off the cache hit path.
    #[inline(never)]
    pub(super) fn copy_run(&self, mut to: u32, mut from: &[u32]) {
        let mut starts = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); COPY_RANGES];
        let mut sizes = [0; COPY_RANGES];
        while !from.is_empty() {
            let (used, ranges) = copy_ranges(from, |slot| self.plain.at(slot), &mut starts, &mut sizes);
            let count = used as u32;
            if ranges == 1 {
                self.copy(to, from[0], count);
            } else {
                // SAFETY: the plain source heap and visible ring are distinct and of the same type.
                // The source lengths sum to count. Only the initialized prefix is used during the call.
                unsafe {
                    self.device.CopyDescriptors(
                        1,
                        &self.ring(to).heap.at(to),
                        Some(&count),
                        ranges as u32,
                        starts.as_ptr(),
                        Some(sizes.as_ptr()),
                        D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    );
                }
            }
            to += count;
            from = &from[used..];
        }
    }

    pub(crate) fn frame(&self) {
        let Some(now) = self.next_frame() else { return };
        self.places.frame();
        {
            let mut c = self.copies.lock().unwrap_or_else(|e| e.into_inner());
            c.frame(now);
            // SAFETY: bytes that were there when they were copied in this frame; the title keeps its frames' heaps for good.
            let changed = c.look.drain(..).filter(|&(address, size, was)| unsafe { sum(address, size) } != was).count();
            self.counts.changed.fetch_add(changed as u64, Relaxed);
        }
        let mut done = Vec::new();
        {
            let mut old = self.old.lock().unwrap_or_else(|e| e.into_inner());
            while old.front().is_some_and(|(since, _)| since + FRAMES <= now) {
                done.extend(old.pop_front().map(|(_, owner)| owner));
            }
        }
        // (Released outside the lock: the last holder of a texture frees it.)
        drop(done);
        self.files.frame();
    }

    /// Counts why something shows nothing, and says the first few whole.
    fn why_of(&self, why: &'static str, what: impl FnOnce() -> String) {
        let first = self.nulls.lock().unwrap_or_else(|e| e.into_inner()).get(why).is_none_or(|n| *n < 4);
        if first {
            tracing::info!(what = what(), why, "PC renderer: a view that shows nothing (counted from here on)");
        }
        self.why(why);
    }

    /// Counts why something shows nothing.
    pub(crate) fn why(&self, why: &str) {
        let mut n = self.nulls.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(c) = n.get_mut(why) {
            *c += 1;
        } else if n.len() < 200 {
            n.insert(why.to_owned(), 1);
        }
    }

    pub(crate) fn line(&self) -> String {
        let c = &self.counts;
        let (buffers, transient) = c.view_totals();
        let mut n: Vec<(String, u64)> = self.nulls.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|(k, v)| (k.clone(), *v)).collect();
        n.sort_by_key(|(_, c)| std::cmp::Reverse(*c));
        n.truncate(12);
        let nothing = self.rays.get().map_or(0, |r| r.nothing);
        let (structures, empty) = self.structures().values().fold((0, 0), |(n, none), s| (n + 1, none + usize::from(s.shows == nothing)));
        let (unborn, its, written) = self.unborn().values().fold((0, 0, 0), |(n, all, uav), v| (n + 1, all + v.len(), uav + usize::from(v.iter().any(|v| v.unordered))));
        format!(
            "views: {} textures ({} MiB) ended with a place that was given back; {unborn} textures nothing was done with yet have {its} ({written} have some for shaders to write); {} records written (highest number {}, {} past the title's slots; {} by the emulation, for want of room; {} kinds of placed textures), {} places of ready tables ({} of them another record's, {} given views of their own when that one changed): {} of buffers, {} of constants ({} off 256 bytes; {} copied, {} KiB, {} of some looked at again had changed), {} of our textures, {} of file textures without memory, {} of others ({} shown; {} waited for by the work that reads them, {} of them in vain, {:.1} ms in all, the longest {:.1}), {structures} of structures for rays ({empty} of them lead to nothing), {} samplers, {} for one draw, {} of memory without a buffer, {} constants without a short address; ring: at most {} of {} blocks in a frame, {} too many; showing nothing: {n:?}",
            c.ended.load(Relaxed),
            c.ended_bytes.load(Relaxed) >> 20,
            c.records.load(Relaxed),
            c.highest.load(Relaxed),
            c.beyond.load(Relaxed),
            c.no_room.load(Relaxed),
            self.shapes.len(),
            c.entries.load(Relaxed),
            c.same.load(Relaxed),
            c.given.load(Relaxed),
            buffers,
            c.constants.load(Relaxed),
            c.off.load(Relaxed),
            c.copied.load(Relaxed),
            c.copied_bytes.load(Relaxed) >> 10,
            c.changed.load(Relaxed),
            c.ours.load(Relaxed),
            c.empty.load(Relaxed),
            c.files.load(Relaxed),
            c.files_shown.load(Relaxed),
            c.brought.load(Relaxed) + c.without.load(Relaxed),
            c.without.load(Relaxed),
            c.bringing.load(Relaxed) as f64 / 1000.0,
            c.bringing_most.load(Relaxed) as f64 / 1000.0,
            c.samplers.load(Relaxed),
            transient,
            c.loose.load(Relaxed),
            c.long.load(Relaxed),
            self.blocks.most.load(Relaxed),
            self.blocks.count,
            self.blocks.over.load(Relaxed),
        )
    }
}

impl Shows for Views {
    fn there(&self, slot: u32, turn: u32) -> bool {
        self.turns[slot as usize].load(Relaxed) == turn
    }

    fn arrived(&self, slot: u32, turn: u32, now: &dyn Fn() -> Seen) {
        {
            let _making = self.places.making(slot);
            if !self.there(slot, turn) {
                return;
            }
            let now = now();
            if matches!(now, Seen::Here { what: None, .. }) {
                self.why("a view the file's texture does not have, now that it is there");
            }
            self.see(slot, now, None);
        }
        self.counts.files_shown.fetch_add(1, Relaxed);
        self.tell_borrowers(slot);
    }

    fn left(&self, slot: u32, turn: u32) {
        {
            let _making = self.places.making(slot);
            if !self.there(slot, turn) {
                return;
            }
            self.turn(slot, None);
            self.stage_file(slot, None, 4);
        }
        self.tell_borrowers(slot);
    }

    fn awaited(&self, slot: u32, turn: u32, now: &dyn Fn() -> bool) {
        let _making = self.places.making(slot);
        if self.there(slot, turn) && now() {
            self.waits[slot as usize].fetch_or(COMING | WORTH | WRITTEN, Release);
        }
    }
}

/// What the engine does with its textures is told to the books of ours.
impl Hears for Views {
    fn made(&self, object: usize, address: u64, drawn: bool) {
        if drawn {
            self.textures.make_room();
            self.textures.made_at(address, object);
        }
        if !files::is_handle(address) {
            self.files.memory_written(address);
        }
    }

    fn written(&self, object: usize, address: u64) {
        if self.textures.get(object).is_some() {
            self.why_of("a texture of ours that the title writes itself", || format!("{object:#x}: {:?}", resources::what(object)));
        }
        self.files.memory_written(address);
    }

    fn gone(&self, object: usize, address: u64, _: bool) {
        self.unborn().remove(&object);
        self.textures.let_go(object, address);
        if files::is_handle(address) {
            self.files.object_gone(address);
        } else {
            self.files.memory_left(address);
        }
    }
}

/// Writes the engine's records of views and samplers for its device ([`super::device`]).
pub(crate) struct Writer {
    views: Arc<Views>,
    /// Where the engine keeps the address of its first persistent record.
    first: usize,
}

impl Writer {
    pub(crate) fn new(views: Arc<Views>, first: usize) -> Writer {
        Writer { views, first }
    }

    /// `record`: the 32 bytes the engine has for the view (0: none).
    fn write(&self, record: u64, words: impl FnOnce(u32) -> Option<Words>) {
        if record == 0 {
            return;
        }
        // SAFETY: a variable of the engine's.
        let first = unsafe { get::<u64>(self.first) };
        let place = record.wrapping_sub(first) / 32;
        let origin = if first != 0 && place < u64::from(TITLE) { place as u32 } else { records::NOWHERE };
        // (There is no room for what it says: then it says nothing, and not what stood there before.)
        let words = words(origin).unwrap_or_else(|| {
            self.views.counts.no_room.fetch_add(1, Relaxed);
            [0; 8]
        });
        // SAFETY: as said above.
        unsafe { (record as *mut Words).write_unaligned(words) };
    }

    pub(super) fn constants(&self, record: u64, address: u64, size: u32) {
        self.write(record, |origin| Some(records::constants(address, size, origin)));
    }

    /// A view of the object at `resource` (0: of nothing).
    pub(super) fn of_object(&self, record: u64, unordered: bool, resource: usize, desc: Option<&[u32; 10]>) {
        self.write(record, |origin| records::of_object(unordered, Name::of(resource), desc, origin));
    }

    /// A view of memory without an object: `resource` describes what lies there, its address stands behind the ten words of `desc`.
    pub(super) fn placed(&self, record: u64, unordered: bool, resource: &[u32; 14], desc: &[u32; 16]) {
        self.write(record, |origin| records::placed(&self.views.shapes, unordered, resource, desc, origin));
    }

    /// A sampler, for which the engine has 16 bytes.
    pub(super) fn sampler(&self, record: u64, desc: &[u32; 27]) {
        if record == 0 {
            return;
        }
        let words = self.views.described.record(desc).unwrap_or_else(|| {
            self.views.why("a sampler for which there is no room");
            [0; 4]
        });
        // SAFETY: the engine's place for it.
        unsafe { (record as *mut samplers::Record).write_unaligned(words) };
    }

    pub(super) fn copied(&self, to: u64, from: u64, count: u32) {
        // SAFETY: records of the engine's, as many as it says; what lies in its persistent heap is told as if it had been written there.
        unsafe {
            std::ptr::copy(from as *const Words, to as *mut Words, count as usize);
            let first = get::<u64>(self.first);
            if first == 0 || count == 0 {
                return;
            }
            let heap_bytes = 32 * u64::from(TITLE);
            if to >= first {
                let off = to - first;
                if off < heap_bytes {
                    let start = (off / 32) as u32;
                    let n = count.min(TITLE - start);
                    for i in 0..n {
                        self.views.entry(start + i, to + 32 * u64::from(i));
                    }
                }
            } else if first - to < 32 * u64::from(count) {
                for i in 0..u64::from(count) {
                    let record = to + 32 * i;
                    let place = record.wrapping_sub(first) / 32;
                    if place < u64::from(TITLE) {
                        self.views.entry(place as u32, record);
                    }
                }
            }
        }
    }
}

/// See [`Views::texels`].
fn texels(device: &ID3D12Device) -> [u128; 2] {
    let read = D3D12_FORMAT_SUPPORT1_BUFFER;
    let mut can = [0; 2];
    for format in 1..128 {
        let mut s = D3D12_FEATURE_DATA_FORMAT_SUPPORT { Format: DXGI_FORMAT(format), ..Default::default() };
        let size = size_of_val(&s) as u32;
        // SAFETY: a plain question, with room for the answer. (It is refused for numbers that are no formats.)
        if unsafe { device.CheckFeatureSupport(D3D12_FEATURE_FORMAT_SUPPORT, (&raw mut s).cast(), size) }.is_ok() {
            for (can, needs) in can.iter_mut().zip([read, read | D3D12_FORMAT_SUPPORT1_TYPED_UNORDERED_ACCESS_VIEW]) {
                *can |= u128::from(s.Support1.0 & needs.0 == needs.0) << format;
            }
        }
    }
    can
}

/// A whole buffer as raw bytes, in a view's words.
fn whole_buffer(bytes: u64, unordered: bool) -> [u32; 10] {
    let mut w = [0u32; 10];
    (w[0], w[1], w[8]) = (39, decode::BUFFER, 1);
    w[if unordered { 4 } else { 6 }] = (bytes / 4).min(u64::from(u32::MAX)) as u32;
    w
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::testgpu::Gpu;

    #[test]
    fn retired_views_keep_only_the_owner_and_age() {
        assert!(size_of::<(u64, Retired)>() < size_of::<(u64, Keep)>());
    }

    #[test]
    fn short_words_and_view_flags_share_one_slot() {
        let slot = SLOTS - 1;
        for short in [short_word(0), short_word(48), short_word(super::super::space::SHORT - 16), BYTES | STRIDE_BIT | SHIFT_OTHER] {
            assert_eq!((short >> 28) & 3, 0);
            assert_eq!(mapped_state(short), 0);
            assert_eq!(table_word(slot, short, true), short);
            assert_eq!(table_word(slot, short, false), short);
        }
        for shift in 0..16 {
            let details = shift_state(shift) | STRIDE_BIT;
            assert_eq!(mapped_state(details) & SHIFT_STATE, shift << 26);
            assert_eq!(table_word(slot, details, true), slot | ((shift / 4) << 28));
            assert_eq!(table_word(slot, details, false), slot);
        }
        assert_eq!(shift_state(TRACED), TRACED_BIT);
        assert_eq!(shift_state(16), SHIFT_OTHER);
        assert_eq!(table_word(slot, TRACED_BIT | STRIDE_BIT, true), slot);
        assert_eq!(table_word(slot, SHIFT_OTHER, true), slot);
    }

    #[test]
    fn persistent_table_updates_keep_the_two_words_together() {
        let last = AtomicU32::new(0);
        assert_eq!(changed_plain(&last, 0, 0), None);
        for slot in [1, TITLE - 1, SLOTS - 1, 0] {
            for shift in 0..4 {
                let packed = slot | shift << 28;
                assert_eq!(changed_plain(&last, slot, packed), Some(slot));
                assert_eq!(last.load(Relaxed), packed);
                assert_eq!(changed_plain(&last, slot, packed), None);
            }
            for short in [short_word(0), short_word(48), BYTES | (3 << 28) | 7] {
                assert_eq!(changed_plain(&last, slot, short), Some(short));
                assert_eq!(changed_plain(&last, slot, short), None);
            }
        }
        assert_eq!(changed_plain(&last, 0, 0), Some(0));
    }

    const NOTHING: Says = Says::Constant { address: 0, size: 0 };

    #[test]
    fn changed_structures_skip_replaced_slots_and_defer_writes() {
        let mut all = Map::default();
        let nothing = 4096;
        all.insert(1, Structure { address: 256, turn: 1, shows: nothing });
        all.insert(2, Structure { address: 512, turn: 1, shows: 512 });
        all.insert(3, Structure { address: 768, turn: 1, shows: 768 });
        all.insert(4, Structure { address: 1024, turn: 1, shows: nothing });
        let turns = [0, 1, 1, 1, 2];
        let there = |slot: u32, s: &Structure| turns[slot as usize] == s.turn;
        let mut checked = Vec::new();
        let mut changed = changed_structures(&mut all, there, |address| {
            checked.push(address);
            if address == 512 { nothing } else { address }
        });
        checked.sort_unstable();
        changed.sort_unstable();
        assert_eq!(checked, [256, 512, 768]);
        assert_eq!(changed, [1, 2]);
        assert!(!all.contains_key(&4));
        // Only the writer holding the slot can publish a new address.
        assert_eq!([all[&1].shows, all[&2].shows, all[&3].shows], [nothing, 512, 768]);
    }

    #[test]
    fn reused_draw_buffers_count_in_both_totals() {
        let counts = Counts::default();
        counts.buffers.store(7, Relaxed);
        counts.transient.store(3, Relaxed);
        let blocks = counts.reused.len() as u32;
        std::thread::scope(|scope| {
            for block in [0, 1, blocks, blocks + 1] {
                let counts = &counts;
                scope.spawn(move || {
                    for offset in 0..BLOCK {
                        counts.reuse(RING + block * BLOCK + offset);
                    }
                });
            }
        });
        let n = u64::from(BLOCK) * 2;
        assert_eq!(counts.reused[0].0.load(Relaxed), n);
        assert_eq!(counts.reused[1].0.load(Relaxed), n);
        assert_eq!(counts.view_totals(), (7 + 2 * n, 3 + 2 * n));
        counts.reused[0].0.store(u64::MAX - n, Relaxed);
        assert_eq!(counts.view_totals(), (6, 2));
        counts.reuse(RING);
        assert_eq!(counts.view_totals(), (7, 3));
    }

    #[test]
    fn a_full_descriptor_ring_refuses_allocations_until_retirement() {
        let b = Blocks::new(2);
        assert_eq!([b.try_take(), b.try_take()], [Some(0), Some(1)]);
        for _ in 0..RING_FRAMES {
            b.frame();
            assert_eq!(b.try_take(), None);
        }
        assert_eq!(b.next.load(Relaxed), 2);
        assert_eq!(b.over.load(Relaxed), RING_FRAMES as u64);
        b.frame();
        assert_eq!(b.try_take(), Some(0));
    }

    #[test]
    fn blocks_go_round_and_say_when_they_are_too_few() {
        let b = Blocks::new(4);
        assert_eq!((b.take(), b.take(), b.take(), b.take()), (0, 1, 2, 3));
        assert_eq!(b.over.load(Relaxed), 0);
        assert_eq!((b.take(), b.over.load(Relaxed)), (0, 1));
        // A frame's blocks are free again when the frames after it have passed.
        (0..RING_FRAMES).for_each(|_| b.frame());
        assert_eq!((b.take(), b.over.load(Relaxed), b.most.load(Relaxed)), (1, 2, 5));
        b.frame();
        assert_eq!((b.take(), b.over.load(Relaxed)), (2, 2));
    }

    #[test]
    fn fragmented_views_keep_order_across_copy_batches() {
        let mut slots: Vec<u32> = (0..15).map(|i| i * 3).collect();
        slots.extend([100, 101, 102, 3, 3, 4, NULL]);
        let mut starts = [D3D12_CPU_DESCRIPTOR_HANDLE::default(); COPY_RANGES];
        let mut sizes = [0; COPY_RANGES];
        let handle = |slot| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: 64 + slot as usize * 32 };
        let mut seen = Vec::new();
        for (used, ranges) in [(18, 16), (4, 3)] {
            assert_eq!(copy_ranges(&slots[seen.len()..], handle, &mut starts, &mut sizes), (used, ranges));
            for i in 0..ranges {
                let slot = ((starts[i].ptr - 64) / 32) as u32;
                seen.extend(slot..slot + sizes[i]);
            }
        }
        assert_eq!(seen, slots);
    }

    /// The heaps, the views every signature has, and buffer views of every kind, with the debug layer's agreement.
    #[test]
    fn the_heap_holds_views_the_card_accepts() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let began = Instant::now();
        let v = Views::new(&gpu.device, space.clone(), textures, tables.clone(), Files::new(&gpu.device).expect("the books")).expect("views");
        println!("the heaps stand after {:?}", began.elapsed());
        let address = (9u64 << 30) + 0x1_2340;
        space.hold(address, 65536).expect("held");
        for (slot, words, unordered) in [
            (3, [0, 1, 0x1688, 0, 3, 0, 10, 20, 0, 0], false),
            (4, [39, 1, 1, 0, 100, 0, 0, 0, 1, 0], true),
            (5, [10, 1, 0x1688, 0, 2, 0, 100, 0, 0, 0], false),
            (6, [42, 1, 2, 0, 100, 0, 0, 0, 0, 0], true),
            (7, whole_buffer(65536, false), false),
        ] {
            v.described_buffer(slot, &words, unordered, address, &NOTHING, false);
        }
        v.constants(8, address & !255, 300, &NOTHING, false);
        v.constants(9, address + 4, 300, &NOTHING, false);
        v.described_buffer(10, &[71, 1, 0, 0, 0, 0, 5, 0, 0, 0], false, address, &NOTHING, false);
        assert_eq!((v.word(3, true), v.word(3, false), v.word(5, true)), (3 | 3 << 28, 3, 5));
        assert_eq!((v.va(3), v.va(9), v.va(10)), (space.va(address) + 3 * 20, 0, 0));
        // Constants up high are named by an address the short form has room for, and can still be named by their slot.
        let short = space.short(address & !255, 300).expect("a short address");
        assert!(v.is_short(8) && !v.is_short(9) && !v.is_short(3));
        assert_eq!((v.word(8, false), v.word(8, true), v.slot_word(8, true), v.va(8)), (short_word(short), short_word(short), 8, space.va(address & !255)));
        // The words of a ready table that begins at record 3, as programs read them.
        for packed in [false, true] {
            let read = gpu.read_buffer(&tables.resource, Views::table(3, packed), 6 * 4);
            let words: Vec<u32> = read.as_chunks::<4>().0.iter().map(|b| u32::from_le_bytes(*b)).collect();
            assert_eq!(words, (3..9).map(|n| v.word(n, packed)).collect::<Vec<_>>());
        }
        v.copy(Views::ring_slot(2, 7), 3, 5);
        v.copy_run(Views::ring_slot(2, 12), &[5, 5, 3, 4, 7, 6, 3, 7, 3, 5, 3, 5, 3, 5, 3, 5, 3, 5, 6]);
        v.sampler(127, &[0x55, 1, 2, 3, 0, 16, 1, 0, 0, 0, 0, 0, 0x4480_0000]);
        let (_, heap) = v.acquire().unwrap();
        gpu.run(|l| v.bind(l, &heap));
        let said = gpu.complaints();
        assert!(said.is_empty(), "{}", said.join(" | "));
        println!("{}", v.line());
    }

    /// Darner #1196. A typed clear must leave the bytes on both sides intact.
    #[test]
    fn a_typed_clear_stays_inside_the_view() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let views = Views::new(&gpu.device, space.clone(), textures, tables, Files::new(&gpu.device).expect("the books")).expect("views");
        let address = (9u64 << 30) + 0x1_0000;
        space.hold(address, 65536).expect("held");
        let (window, at) = space.place_of_any(address).expect("buffer");
        let mut expected = vec![0xaa; 8192];
        gpu.write_buffer(window, at, &expected);
        // R32_UINT, starting at element 3, with 256 elements.
        views.described_buffer(70, &[42, 1, 3, 0, 256, 0, 0, 0, 0, 0], true, address, &NOTHING, false);
        let (_, heap) = views.acquire().unwrap();
        gpu.run(|list| {
            // SAFETY: both descriptors name the same backed range of this buffer. The heaps and window outlive the list.
            unsafe {
                views.bind(list, &heap);
                list.ClearUnorderedAccessViewUint(heap.card(70), views.plain.at(70), window, &[0; 4], &[]);
            }
        });
        expected[12..12 + 1024].fill(0);
        let actual = gpu.read_buffer(window, at, expected.len() as u64);
        assert_eq!(actual.iter().zip(&expected).position(|(a, b)| a != b), None);
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    /// The engine keeps copies of a view's record for longer than what it is a view of, and the object's place has another one by then: a buffer in
    /// place of a depth texture's stencil took the card down, a buffer in place of a buffer would be shown as it.
    #[test]
    fn a_record_shows_nothing_of_what_came_after_its_object() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        use crate::render::resources::tests::{another_at, buffer, plain};
        let Some(gpu) = Gpu::get() else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let v = Views::new(&gpu.device, space.clone(), textures.clone(), tables, Files::new(&gpu.device).expect("the books")).expect("views");
        let memory = 9u64 << 30;
        space.hold(memory, 65536).expect("held");
        let depth = [3, 0, 0, 0, 64, 0, 64, 1 | 1 << 16, 20, 1, 0, 0, 2, 0];
        let (stencil, texels) = ([22, 4, 0x1688, 0, 0, 1, 0, 0, 0, 0], [41, 1, 0x1688, 0, 0, 0, 16, 0, 0, 0]);
        for (object, words) in [(plain(depth, 0x5000_0000), stencil), (buffer(memory, 4096), texels)] {
            let record = records::of_object(false, Name::of(object), Some(&words), 60).expect("room");
            let at = record.as_ptr() as u64;
            textures.of(object, &depth).expect("a texture").depth();
            // SAFETY: a record of the test's.
            unsafe { v.record(60, at) };
            // SAFETY: a record of the test's with a live object.
            assert_eq!(unsafe { v.raw_bytes(&record, |_| {}) }, None, "neither a texture nor a typed view exposes raw bytes");
            let shown = (v.shown(60).is_some(), v.va(60));
            assert_eq!(shown, if words == stencil { (true, 0) } else { (false, space.va(memory)) });
            textures.let_go(object, 0x5000_0000);
            assert_eq!(crate::render::objects::tests::call!(object, 0x10), 0);
            // Gone, and then with a buffer in its place.
            for next in [false, true] {
                if next {
                    another_at(object, memory, 4096);
                    assert!(resources::what(object).is_some());
                }
                // SAFETY: as above.
                unsafe {
                    v.record(60, at);
                    assert_eq!((v.shown(60), v.va(60), v.raw_bytes(&record, |_| {}), v.bytes_shown(at)), (None, 0, None, None));
                }
            }
        }
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        // SAFETY: a plain question.
        unsafe { gpu.device.GetDeviceRemovedReason() }.expect("the card is there");
    }

    /// The engine gives up all its pictures and makes others in one frame: the old ones go first, though places still show them and frames would
    /// have to pass, if the card is through with the lists that may use them.
    #[test]
    fn what_was_given_up_makes_room_for_what_is_made() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let v = Views::new(&gpu.device, space, textures.clone(), tables, Files::new(&gpu.device).expect("the books")).expect("views");
        // Whether the lists are through, and how many were to go each time that was asked.
        let asked = Arc::new(Mutex::new((false, Vec::new())));
        let (of, who) = (Arc::downgrade(&v), asked.clone());
        textures.on_want_of_room(Box::new(move |these| {
            let mut asked = who.lock().unwrap();
            asked.1.push(these.len());
            if !asked.0 {
                return Err([0, 1]);
            }
            of.upgrade().expect("the views").let_go_of(these);
            Ok(())
        }));
        let times = || asked.lock().unwrap().1.clone();
        // The engine makes an object for another one.
        let another = || v.made(0xf000, 0x5000_0000, true);
        let shape = [3, 0, 0, 0, 64, 0, 64, 1 | 1 << 16, 28, 1, 0, 0, 1, 0];
        let make = |object: usize| Arc::downgrade(&textures.of(object, &shape).expect("a texture"));
        let there = |all: &[&std::sync::Weak<Tex>]| all.iter().map(|t| t.strong_count() > 0).collect::<Vec<_>>();
        let (first, second, had, stays) = (make(0x7000), make(0x8000), make(0xa000), make(0x9000));
        // One is shown in two places, one in a place that showed the other before, and one goes on being used.
        for (slot, object) in [(101, 0x7000), (102, 0x7000), (103, 0x7000), (103, 0x8000), (104, 0x9000)] {
            v.own(slot, object, &shape, None, false);
        }
        textures.let_go(0x7000, 0);
        textures.let_go(0x8000, 0);
        // It is not much, so frames may pass.
        another();
        assert_eq!((times(), there(&[&first, &second])), (vec![], vec![true; 2]));
        // It is, but the card is not through: they stay, and in this frame nobody waits again.
        textures.enough.store(1, Relaxed);
        another();
        another();
        assert_eq!((times(), there(&[&first, &second])), (vec![2], vec![true; 2]));
        assert!(v.shown(101).is_some());
        // In the next one it is, and one more was given up, which somebody else has: the others are gone before anything is made, what showed them
        // shows nothing, and copies of views from before are none any more.
        textures.frame();
        let has = had.upgrade();
        textures.let_go(0xa000, 0);
        asked.lock().unwrap().0 = true;
        let went = v.went();
        another();
        assert_eq!((times(), there(&[&first, &second, &had, &stays])), (vec![2, 3], vec![false, false, true, true]));
        assert_eq!([101, 102, 103, 104].map(|slot| v.shown(slot).is_some()), [false, false, false, true]);
        assert_ne!(v.went(), went);
        // That one waits for its frames, whether it is had until then or not.
        assert_eq!(textures.waiting.load(Relaxed), 0);
        drop(has);
        another();
        assert_eq!((times().len(), there(&[&had]), textures.given_up() > 0), (2, vec![true], true));
        (0..=FRAMES).for_each(|_| textures.frame());
        assert_eq!((times().len(), textures.waiting.load(Relaxed), there(&[&had]), textures.given_up()), (2, 0, vec![false], 0));
        // By frames alone it goes as before.
        textures.enough.store(u64::MAX, Relaxed);
        textures.let_go(0x9000, 0);
        (0..=FRAMES).for_each(|_| textures.frame());
        assert_eq!((there(&[&stays]), textures.waiting.load(Relaxed)), (vec![true], 0));
        v.turn(104, None);
        (0..=FRAMES).for_each(|_| v.frame());
        assert_eq!(there(&[&stays]), [false]);
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    /// What is said to be a format for buffers is one, and what is none is refused before the card hears of it.
    #[test]
    fn a_buffer_is_shown_in_the_formats_there_are_for_it() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let v = Views::new(&gpu.device, space.clone(), textures, tables, Files::new(&gpu.device).expect("the books")).expect("views");
        let address = (9u64 << 30) + 0x1_0000;
        space.hold(address, 65536).expect("held");
        let shown = |format: u32, unordered: bool| {
            let mut words = [0; 10];
            (words[0], words[1], words[if unordered { 4 } else { 6 }]) = (format, 1, 16);
            v.described_buffer(70, &words, unordered, address, &NOTHING, false);
            v.va(70) != 0
        };
        // Plain numbers and decimals, as the game's programs read and write them; a depth, a stencil, a compressed one.
        for format in [2, 6, 10, 16, 24, 26, 28, 34, 36, 41, 42, 54, 56, 57, 61, 62] {
            assert!(shown(format, false) && (format == 6 || shown(format, true)), "{format}");
        }
        for format in [19, 20, 21, 22, 40, 44, 45, 46, 47, 55, 71] {
            assert!(!shown(format, false) && !shown(format, true), "{format}");
        }
        (0..128).for_each(|format| _ = (shown(format, false), shown(format, true)));
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        // SAFETY: a plain question.
        unsafe { gpu.device.GetDeviceRemovedReason() }.expect("the card is there");
    }

    /// What the engine has no object for is a view of nothing, of the kind the programs take it for: they read noughts there, and what they write
    /// goes nowhere.
    #[test]
    fn views_of_nothing_are_of_the_kind_that_was_asked_for() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        const READS: &str = "struct Rows { uint4 row[4]; }; RWByteAddressBuffer o : register(u0);
            [RootSignature(\"RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), UAV(u0)\")] [numthreads(1, 1, 1)] void main() {
                ByteAddressBuffer bytes = ResourceDescriptorHeap[60]; Texture2D<float4> flat = ResourceDescriptorHeap[61];
                Texture2DArray<float4> layers = ResourceDescriptorHeap[62]; Texture3D<float4> deep = ResourceDescriptorHeap[63];
                ConstantBuffer<Rows> rows = ResourceDescriptorHeap[64];
                RWByteAddressBuffer to = ResourceDescriptorHeap[65]; RWTexture2D<float4> flat_to = ResourceDescriptorHeap[66];
                RWTexture3D<float4> deep_to = ResourceDescriptorHeap[67]; RWTexture2DArray<float4> layers_to = ResourceDescriptorHeap[68];
                to.Store(16, 7); flat_to[uint2(1, 1)] = 1; deep_to[uint3(1, 1, 1)] = 1; layers_to[uint3(1, 1, 1)] = 1;
                o.Store(0, bytes.Load(4)); o.Store(4, asuint(flat.Load(int3(1, 1, 0)).x)); o.Store(8, asuint(layers.Load(int4(1, 1, 0, 0)).x));
                o.Store(12, asuint(deep.Load(int4(1, 1, 0, 0)).x)); o.Store(16, rows.row[1].y); o.Store(20, rows.row[3].w); o.Store(24, to.Load(16)); }";
        let (Some(gpu), Some(code)) = (Gpu::get(), crate::render::pipelines::tests::compiled("cs_6_6", READS)) else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let v = Views::new(&gpu.device, space.clone(), textures, tables, Files::new(&gpu.device).expect("the books")).expect("views");
        let resource = resources::Name { object: 0, turn: 0 };
        let of = |format: u32, dimension: u32| {
            let mut d = [0; 10];
            (d[0], d[1]) = (format, dimension);
            Some(d)
        };
        for (slot, format, dimension) in [(60, 39, 1), (61, 28, 4), (62, 28, 5), (63, 28, 8)] {
            v.describe(slot, &Says::Shader { resource, desc: of(format, dimension) });
        }
        v.describe(64, &NOTHING);
        for (slot, format, dimension) in [(65, 39, 1), (66, 28, 4), (67, 28, 8), (68, 28, 5)] {
            v.describe(slot, &Says::Unordered { resource, desc: of(format, dimension) });
        }
        let out = 20u64 << 30;
        space.hold(out, 4096).expect("held");
        // SAFETY: a program of ours with its own signature; heaps, views and memory that live until the list has run.
        unsafe {
            let signature: ID3D12RootSignature = gpu.device.CreateRootSignature(0, &code).expect("a signature");
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(signature.clone())),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            };
            let state: ID3D12PipelineState = gpu.device.CreateComputePipelineState(&desc).expect("a pipeline");
            let (_, heap) = v.acquire().unwrap();
            gpu.run(|l| {
                v.bind(l, &heap);
                l.SetComputeRootSignature(&signature);
                l.SetPipelineState(&state);
                l.SetComputeRootUnorderedAccessView(0, space.va(out));
                l.Dispatch(1, 1, 1);
            });
            let (buffer, at) = space.place(out).expect("memory");
            assert_eq!(gpu.read_buffer(buffer, at, 28), [0; 28]);
            gpu.device.GetDeviceRemovedReason().expect("the card is there");
        }
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    /// A slot whose texture the engine streams shows what there is of it, then what comes, and nothing when the engine has given it up. The card
    /// reads the texels through the slot.
    #[test]
    fn a_slot_shows_what_its_handle_has() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        use crate::render::files_tiles::{self as tiles, tests as painted};
        use crate::render::files::Landing;
        use crate::render::handles::{Kind, Range};
        const READS: &str = "cbuffer View : register(b0) { uint slot; }; RWByteAddressBuffer o : register(u0);
            [RootSignature(\"RootFlags(CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED), RootConstants(num32BitConstants=1, b0), UAV(u0)\")] [numthreads(4, 1, 1)] void main(uint i : SV_DispatchThreadID) {
                Texture2D<float4> of = ResourceDescriptorHeap[slot];
                uint4 c = uint4(of.Load(int3(i, 3, 0)) * 255.0 + 0.5); o.Store(4 * i, c.x | c.y << 8 | c.z << 16 | c.w << 24); }";
        let (Some(gpu), Some(code)) = (Gpu::get(), crate::render::pipelines::tests::compiled("cs_6_6", READS)) else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let files = Files::new(&gpu.device).expect("the books");
        let v = Views::new(&gpu.device, space.clone(), textures, tables, files.clone()).expect("views");
        let port = files.clone();
        let key = painted::described(3, 256, 256, 1, 9, 28);
        let layout = tiles::layout(&key).expect("a layout");
        let (tiled, pieces) = painted::painted(&layout, 3);
        let brought = |first: u32| {
            let size = layout.bytes_from(first);
            let of = Range { kind: Kind::Whole, desc: key, first, cpu_read: false, shifted: false, content: None };
            let handle = port.hand_out(&of);
            let at = port.read_into(handle, 0, size) as usize;
            // SAFETY: memory of the read.
            unsafe { std::ptr::copy_nonoverlapping(tiled.as_ptr(), at as *mut u8, size as usize) };
            let Landing::Texture(memory, 0) = port.landing(at, size as usize) else { panic!("no place") };
            port.bytes_landed(&memory, 0, size as usize, true);
            port.issued(handle);
            handle
        };
        let record = |handle: u64, first: u32| {
            let mut desc = [0; 16];
            (desc[0], desc[1], desc[2], desc[4], desc[5]) = (28, 4, 0x1688, first, u32::MAX);
            (desc[10], desc[11]) = (handle as u32, (handle >> 32) as u32);
            Says::Placed { unordered: false, resource: key, desc }
        };
        let out = 20u64 << 30;
        space.hold(out, 4096).expect("held");
        let signature: ID3D12RootSignature = unsafe { gpu.device.CreateRootSignature(0, &code) }.expect("a signature");
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(signature.clone())),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        };
        // SAFETY: a program of ours with its own signature.
        let state: ID3D12PipelineState = unsafe { gpu.device.CreateComputePipelineState(&desc) }.expect("a pipeline");
        // The fourth row of the first level a slot shows.
        let read = |heap: &Visible, slot: u32| -> Vec<u8> {
            // SAFETY: heaps, views and memory that live until the list has run.
            gpu.run(|l| unsafe {
                v.bind(l, heap);
                l.SetComputeRootSignature(&signature);
                l.SetPipelineState(&state);
                l.SetComputeRoot32BitConstant(0, slot, 0);
                l.SetComputeRootUnorderedAccessView(1, space.va(out));
                l.Dispatch(1, 1, 1);
            });
            let (buffer, at) = space.place(out).expect("memory");
            gpu.read_buffer(buffer, at, 16)
        };
        let reads = |slot| read(&v.acquire().unwrap().1, slot);
        let row = |level: u32| pieces[&(level, 0)][3 * 4 * (256 >> level) as usize..][..16].to_vec();
        let counts = || [&v.counts.brought, &v.counts.without].map(|c| c.load(Relaxed));

        // On its way: whoever needs it waits.
        let (_, original) = v.acquire().unwrap();
        assert_eq!(v.block(0), Some(0));
        let coarse = brought(3);
        v.describe(50, &record(coarse, 3));
        assert!(v.is_coming(50));
        assert_eq!(v.file_slot(50, 0, || None), None, "a full ring must leave the snapshot retryable");
        let pending = v.file_slot(50, 0, || Some(Views::ring_slot(0, 1))).unwrap();
        v.describe(50, &record(coarse, 3));
        assert_eq!(v.file_slot(50, 0, || unreachable!()).unwrap(), pending);
        v.describe(55, &record(coarse, 3));
        let mut heap = [[0u32; 8]; 56];
        // SAFETY: this record has no borrowers and the test owns the heap.
        unsafe { v.given_back(55, heap[55].as_mut_ptr() as u64) };
        std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(5));
                files.settle();
            });
            v.bring(50);
        });
        assert_eq!((v.is_coming(50), counts(), reads(50)), (false, [1, 0], vec![0; 16]));
        let low = v.file_slot(50, 0, || Some(Views::ring_slot(0, 2))).unwrap();
        assert_eq!((reads(pending), reads(low)), (vec![0; 16], row(3)));
        assert_eq!(reads(55), vec![0; 16], "returning a pending slot cancels its arrival");
        v.frame();
        let (_, coarse_heap) = v.acquire().unwrap();
        assert_eq!(read(&original, 50), vec![0; 16]);
        // A finer one is on its way: until it is there the slot shows what it did.
        let fine = brought(0);
        v.describe(50, &record(fine, 0));
        assert_eq!((v.is_coming(50), reads(50)), (true, row(3)));
        let next = Views::ring_slot(v.block(1).unwrap(), 0);
        assert_eq!(v.file_slot(50, 1, || Some(next)), Some(next));
        assert_eq!(reads(next), row(3));
        // Alternating recorders reuse their own heap's copy without spending another ring slot.
        for (frame, slot) in [(0, low), (1, next), (0, low)] {
            assert_eq!(v.file_slot(50, frame, || unreachable!()), Some(slot));
        }
        files.settle();
        assert_eq!((v.current_file_slot(50, 0), v.current_file_slot(50, 1)), (None, None));
        assert_eq!((v.is_coming(50), reads(50), read(&original, low)), (false, row(3), row(3)));
        v.frame();
        assert_eq!(reads(50), row(0));
        assert_eq!(read(&coarse_heap, 50), row(3));
        drop(coarse_heap);
        drop(original);
        // It is there: seen at once, by a draw's own view as well, from the level each asks for.
        v.describe(51, &record(fine, 2));
        let block = v.block(2).unwrap();
        v.describe(Views::ring_slot(block, 0), &record(fine, 1));
        assert_eq!((v.is_coming(51), reads(51), reads(Views::ring_slot(block, 0))), (false, vec![0; 16], row(1)));
        // A recorded descriptor and a run assembled from it still show the earlier level.
        let saved = v.file_slot(51, 2, || Some(Views::ring_slot(block, 3))).unwrap();
        v.describe(51, &record(fine, 2));
        assert_eq!(v.file_slot(51, 2, || unreachable!()).unwrap(), saved);
        // An identical worker result still counts as an arrival, including when more writes follow.
        let Some(Keep::File(current)) = v.keeps[51 % SHARDS].0.lock().unwrap().get(&51).cloned() else { panic!() };
        let turn = v.turns[51].load(Relaxed);
        v.awaited(51, turn, &|| true);
        let first = v.waits[51].load(Acquire) / CAME;
        for (i, coming) in [true, false].into_iter().enumerate() {
            v.arrived(51, turn, &|| Seen::Here { what: Some(current.clone()), coming });
            let flags = v.waits[51].load(Acquire);
            assert_eq!(flags / CAME, (first + i as u8 + 1) % COUNTED);
            assert_eq!(flags % CAME, if coming { COMING | WORTH | WRITTEN } else { 0 });
            assert_eq!(v.file_slot(51, 2, || unreachable!()).unwrap(), saved);
        }
        for i in 0..current.words.len() {
            let mut changed = current.clone();
            changed.words[i] ^= 1;
            assert!(!current.same_view(&changed));
        }
        // An overlapping recorder cannot use a snapshot on another heap.
        assert_eq!(v.current_file_slot(51, 1), None);
        v.describe(51, &record(fine, 0));
        assert_ne!(v.file_slot(51, 2, || Some(Views::ring_slot(block, 7))).unwrap(), saved);
        v.copy_run(saved + 1, &[saved, 51]);
        assert_eq!((reads(saved), reads(saved + 1), reads(saved + 2)), (row(2), row(2), row(0)));
        // One that is not there, nor on its way, and one without memory.
        port.release(coarse);
        v.frame();
        v.describe(52, &record(coarse, 3));
        v.describe(53, &record(0, 0));
        assert_eq!((v.is_coming(52), v.is_coming(53), reads(52), reads(53)), (false, false, vec![0; 16], vec![0; 16]));
        // Given up: the frames that may still read it have it.
        port.release(fine);
        (0..FRAMES - 1).for_each(|_| v.frame());
        assert_eq!(reads(50), row(0));
        v.frame();
        assert_eq!((v.shown(50), reads(50), counts()), (None, vec![0; 16], [1, 0]));
        // One the title writes itself, and faster than it is brought: whoever needs it waits for what was written before he came, and no longer.
        let at = tiled.as_ptr() as u64;
        v.describe(54, &record(at, 0));
        assert!(v.is_coming(54));
        files.settle();
        v.frame();
        assert_eq!((v.is_coming(54), reads(54)), (false, row(0)));
        files.memory_written(at);
        assert!(v.is_coming(54));
        std::thread::scope(|s| {
            let waits = s.spawn(|| v.bring(54));
            std::thread::sleep(Duration::from_millis(2));
            for _ in 0..2 {
                files.memory_written(at);
                files.once();
            }
            waits.join().expect("he goes on");
        });
        assert_eq!((v.is_coming(54), counts()), (true, [2, 0]));
        files.settle();
        assert_eq!((v.is_coming(54), reads(54)), (false, row(0)));
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    /// Corners' positions begin on any four bytes of the game's buffers. A program reads two of them through each view.
    #[test]
    fn three_floats_are_read_wherever_they_begin() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        const READS: &str = "Buffer<float3> of : register(t0); RWByteAddressBuffer o : register(u0);
            [RootSignature(\"DescriptorTable(SRV(t0)), UAV(u0)\")] [numthreads(1, 1, 1)] void main() { o.Store3(0, asuint(of[0])); o.Store3(12, asuint(of[1])); }";
        let (Some(gpu), Some(code)) = (Gpu::get(), crate::render::pipelines::tests::compiled("cs_6_6", READS)) else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let v = Views::new(&gpu.device, space.clone(), textures, tables, Files::new(&gpu.device).expect("the books")).expect("views");
        let out = (20u64 << 30) + 0x4000;
        space.hold(out, 4096).expect("held");
        let base = (160u64 << 30) + 0x55_0010;
        space.hold(base, 4096).expect("held");
        let all: Vec<f32> = (0..64).map(|n| n as f32 + 0.5).collect();
        // SAFETY: our own numbers.
        unsafe { space.write(base, all.as_ptr().cast(), 256) }.expect("written");
        let begins = [0u32, 1, 2, 3, 7, 20];
        for (slot, first) in (30..).zip(begins) {
            let view = BufferView { unordered: false, form: Form::Typed { format: 6, texel: 12 }, address: base + 4 * u64::from(first), count: 2, shift: 0, stride: 12 };
            assert!(v.buffer(slot, &view), "a view of floats from number {first} on");
        }
        // SAFETY: a program of ours with its own signature; heaps, views and memory that live until the list has run.
        unsafe {
            let signature: ID3D12RootSignature = gpu.device.CreateRootSignature(0, &code).expect("a signature");
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(signature.clone())),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            };
            let state: ID3D12PipelineState = gpu.device.CreateComputePipelineState(&desc).expect("a pipeline");
            let (_, heap) = v.acquire().unwrap();
            gpu.run(|l| {
                v.bind(l, &heap);
                l.SetComputeRootSignature(&signature);
                l.SetPipelineState(&state);
                for (n, slot) in (0..begins.len() as u32).map(|n| (n, 30 + n)) {
                    l.SetComputeRootDescriptorTable(0, heap.card(slot));
                    l.SetComputeRootUnorderedAccessView(1, space.va(out) + 32 * u64::from(n));
                    l.Dispatch(1, 1, 1);
                }
            });
        }
        let (buffer, at) = space.place(out).expect("memory");
        for (n, first) in begins.into_iter().enumerate() {
            let read: Vec<f32> = gpu.read_buffer(buffer, at + 32 * n as u64, 24).as_chunks::<4>().0.iter().map(|b| f32::from_le_bytes(*b)).collect();
            assert_eq!(read, all[first as usize..][..6], "from number {first} on");
        }
        assert_eq!((v.counts.between.load(Relaxed), gpu.complaints()), (0, Vec::new()));
    }

    /// The engine writes a buffer's views before it says that it made it. When it takes its time they show the title's memory until then.
    #[test]
    fn a_view_follows_its_buffer_to_the_cards_memory() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        use windows::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
        let Some(gpu) = Gpu::get() else { return };
        pieces::open_with(&gpu.device).expect("a device that opens memory");
        let piece = pieces::new(16 << 20, 0).expect("a piece") as u64;
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let v = Views::new(&gpu.device, space.clone(), textures, tables.clone(), Files::new(&gpu.device).expect("the books")).expect("views");
        let memory = vec![0u64; 4 * TITLE as usize];
        let heap = memory.as_ptr() as u64;
        let device = Writer::new(v.clone(), (&raw const heap) as usize);
        let at = |slot: u32| heap + 32 * u64::from(slot);
        let write = |slot: u32, address: u64| {
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[2], desc[4], desc[6], desc[8]) = (39, 1, 0x1688, 0, 16, 1);
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            device.placed(at(slot), false, &[1; 14], &desc);
            // SAFETY: a record in memory of this test's.
            unsafe { v.record(slot, at(slot)) };
        };
        let words = |slot: u32| gpu.read_buffer(&tables.resource, Views::table(slot, true), 4);
        // Two buffers in different 64 KiB, and somebody has a copy of the first one's record.
        let (a, b) = (piece + 5 * 65536 + 256, piece + 9 * 65536 + 4);
        write(100, a);
        write(101, b);
        // SAFETY: as above.
        unsafe {
            std::ptr::copy_nonoverlapping(at(100) as *const Words, at(5000) as *mut Words, 1);
            v.entry(5000, at(5000));
        }
        assert_eq!(v.of(5000), 100);
        std::thread::sleep(2 * ANNOUNCED);
        v.settle();
        let shown = [a, b].map(|a| space.va(a));
        assert_eq!((space.may_go(a), space.may_go(b), [100, 101].map(|s| v.va(s))), (true, true, shown));
        // The first is announced: its view shows the card's memory now. Nothing happens to the other's, which has another view by then.
        assert_eq!(space.hold(a, 1024), Ok(true));
        v.moved(a, 1024);
        assert_eq!((v.va(100), v.va(100) != shown[0], v.of(5000)), (space.va(a), true, 100));
        assert!(words(5000) == words(100));
        // (Not either where the title's memory was shown before, to somebody who had an address alone. The view is written, and then comes the buffer.)
        let c = piece + 20 * 65536;
        assert_eq!(space.show(c + 512, 8, Wants::Always("a test")), Ok(true));
        write(102, c);
        let before = space.va(c);
        assert_eq!((v.va(102), space.hold(c, 4096)), (before, Ok(true)));
        v.moved(c, 4096);
        assert!(v.va(102) != before && v.va(102) == space.va(c));
        write(101, a + 16);
        assert_eq!(space.hold(b, 1024), Ok(true));
        v.moved(b, 1024);
        v.moved(a, 1024);
        assert_eq!((v.va(101), v.counts.moved.load(Relaxed), v.loose.lock().unwrap().len()), (space.va(a + 16), 2, 0));
        // Streamed memory is never shown for such a view. It names the buffer's place on the card from the beginning, however late that is announced.
        // SAFETY: a plain reservation of this test's.
        let streamed = unsafe { VirtualAlloc(None, 1 << 20, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as u64 + 3 * 65536;
        write(103, streamed);
        std::thread::sleep(2 * ANNOUNCED);
        v.settle();
        assert_eq!((space.is_shown(streamed), space.opened_by_address(), space.hold(streamed, 1024)), (false, 0, Ok(false)));
        assert_eq!(v.va(103), space.va(streamed));
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    /// The engine's persistent heap as its device and its tables' writers leave it: a copy of a record needs no view, unless its original
    /// is another by now.
    #[test]
    fn a_ready_tables_place_names_the_view_it_has_a_copy_of() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let v = Views::new(&gpu.device, space.clone(), textures, tables.clone(), Files::new(&gpu.device).expect("the books")).expect("views");
        let memory = vec![0u64; 4 * TITLE as usize];
        let heap = memory.as_ptr() as u64;
        let device = Writer::new(v.clone(), (&raw const heap) as usize);
        let at = |slot: u32| heap + 32 * u64::from(slot);
        let address = 9u64 << 30;
        space.hold(address, 65536).expect("held");
        let buffer = |slot: u32, first: u32| {
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[2], desc[4], desc[6], desc[8]) = (39, 1, 0x1688, first, 16, 1);
            (desc[10], desc[11]) = (address as u32, (address >> 32) as u32);
            device.placed(at(slot), false, &[1; 14], &desc);
        };
        let words = |slot: u32| {
            let read = |packed| gpu.read_buffer(&tables.resource, Views::table(slot, packed), 4);
            [false, true].map(|packed| u32::from_le_bytes(read(packed).try_into().unwrap()))
        };
        // SAFETY: records in memory of this test's.
        unsafe {
            buffer(100, 5);
            v.record(100, at(100));
            let copy = |from: u32, to: u32| std::ptr::copy_nonoverlapping(at(from) as *const Words, at(to) as *mut Words, 1);
            copy(100, 5000);
            for n in 1..3 {
                v.entry(5000, at(5000));
                assert_eq!((v.of(5000), v.of(100), v.counts.same.load(Relaxed)), (100, 100, n));
                assert_eq!((words(5000), words(100)), ([100, 100 | 1 << 28], [100, 100 | 1 << 28]));
            }
            assert_eq!(v.counts.buffers.load(Relaxed), 1, "one view for all of them");
            // The original is another view now: the copy goes on showing what it showed, in its own slot, and nobody has to say so.
            buffer(100, 6);
            v.record(100, at(100));
            assert_eq!((v.of(5000), v.va(5000), v.va(100)), (5000, space.va(address + 20), space.va(address + 24)));
            assert_eq!((words(5000), words(100)), ([5000, 5000 | 1 << 28], [100, 100 | 2 << 28]));
            assert_eq!(v.counts.given.load(Relaxed), 1);
            // Copied again, by the device this time, it is the new one: of its own for a while, then the original's.
            device.copied(at(5000), at(100), 1);
            assert_eq!((v.of(5000), v.va(5000)), (5000, space.va(address + 24)));
            (0..200).for_each(|_| v.frame());
            v.entry(5000, at(5000));
            assert_eq!((v.of(5000), words(5000)), (100, [100, 100 | 2 << 28]));
            // A place the engine writes one view after the other into, to copy each away, and tells nobody of.
            for (n, to) in (7..).zip(5010..5014) {
                buffer(101, n);
                copy(101, to);
                v.entry(to, at(to));
            }
            assert_eq!((5010..5014).map(|to| (v.of(to), v.va(to))).collect::<Vec<_>>(), (0..4).map(|n| (5010 + n, space.va(address + 28 + 4 * u64::from(n)))).collect::<Vec<_>>());
            assert_eq!(v.va(101), 0, "it was never spoken of");
            // What the engine makes right in the table.
            device.constants(at(5001), address + 256, 256);
            v.entry(5001, at(5001));
            let short = short_word(space.short(address + 256, 256).expect("a short address"));
            assert_eq!((v.of(5001), v.va(5001), words(5001)), (5001, space.va(address + 256), [short; 2]));
            // A place that held a copy, written as a view of its own.
            buffer(5000, 8);
            v.record(5000, at(5000));
            assert_eq!((v.of(5000), words(5000)), (5000, [5000; 2]));
            // An original that is given back, once no list reads it: it keeps nothing alive, and the copy shows what it did.
            let shape = [3, 0, 0, 0, 64, 0, 64, 1 | 1 << 16, 28, 1, 0, 0, 1, 0];
            let object = 0x7000usize;
            let texture = v.textures.of(object, &shape).expect("a texture");
            let holders = || Arc::strong_count(&texture);
            let before = holders();
            buffer(102, 20);
            v.record(102, at(102));
            copy(102, 5020);
            v.entry(5020, at(5020));
            assert_eq!(v.of(5020), 102);
            v.own(102, object, &shape, None, false);
            assert_eq!(holders(), before + 1);
            v.given_back(102, at(102));
            assert_eq!((v.of(5020), v.va(5020), v.va(102)), (5020, space.va(address + 80), 0));
            (0..FRAMES).for_each(|_| v.frame());
            assert_eq!((holders(), v.counts.ended.load(Relaxed)), (before, 0));
            // (One that shows a buffer is left as it is.)
            v.given_back(100, at(100));
            assert_eq!(v.va(100), space.va(address + 24));
            // One made for a draw, somewhere else, copied into a table: it has no original.
            let mine = [0u64; 4];
            device.constants(mine.as_ptr() as u64, address + 512, 48);
            assert_eq!(Views::constants_at(mine.as_ptr() as u64), Some((address + 512, 48)));
            device.copied(at(5002), mine.as_ptr() as u64, 1);
            assert_eq!((v.of(5002), v.va(5002)), (5002, space.va(address + 512)));
        }
        let c = &v.counts;
        assert_eq!((c.entries.load(Relaxed), c.same.load(Relaxed), c.no_room.load(Relaxed)), (11, 4, 0));
        let said = gpu.complaints();
        assert!(said.is_empty(), "{}", said.join(" | "));
    }

    #[test]
    fn says_shadows_shifts_and_strides_losslessly_and_tracks_kept_bitset() {
        assert!(size_of::<Shard<Map<u32, Keep>>>() >= 64);
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let v = Views::new(&gpu.device, space, textures, tables, Files::new(&gpu.device).expect("files")).expect("views");
        let slot = 42u32;
        let (_, mut visible) = v.acquire().unwrap();
        // SAFETY: slot < SLOTS, inside the mapped GPU-upload buffer owned by this heap.
        let read = |m: &Mapped, at: u32| unsafe { (m.cpu as *const u32).add(at as usize).read_volatile() };
        // Unaligned shift (2), aligned shifts (4, 12), TRACED (0x80), consecutive non-zero strides,
        // >=16 SHIFT_OTHER values, and reset to 0 must all reflect in shifts/strides.
        for (shift, stride, want_shift, want_traced) in [
            (0, 0, 0, false),
            (4, 16, 1, false),
            (4, 32, 1, false),
            (2, 0, 0, false),
            (0, 0, 0, false),
            (12, 32, 3, false),
            (20, 0, 0, false),
            (24, 0, 0, false),
            (TRACED, 0, 0, true),
            (0, 0, 0, false),
        ] {
            v.write(slot, 0x1000, 0, Some((shift, stride)), |to| {
                // SAFETY: the test owns the plain descriptor at this slot.
                unsafe { v.device.CreateShaderResourceView(None, Some(&Views::null_desc(4)), to) };
            });
            assert_eq!(read(&visible.shifts, slot), shift, "shift={shift}");
            assert_eq!(read(&visible.strides, slot), stride, "stride={stride}");
            assert_eq!(v.shift(slot), want_shift, "shift() for {shift}");
            assert_eq!(v.traced(slot), want_traced, "traced() for {shift}");
            // A different heap must receive the raw byte shift, even for unaligned views and ray structures.
            v.frame();
            visible = v.acquire().unwrap().1;
            assert_eq!((read(&visible.shifts, slot), read(&visible.strides, slot)), (shift, stride));
        }
        // Kept bitset tracks persistent texture ownership and clears on turn(slot, None).
        assert!(!v.is_kept(slot) && v.shown(slot).is_none());
        let shape = [3, 0, 0, 0, 64, 0, 64, 1 | 1 << 16, 28, 1, 0, 0, 1, 0];
        let _tex = v.textures.of(0x9000, &shape).expect("texture");
        v.own(slot, 0x9000, &shape, None, false);
        assert!(v.is_kept(slot) && v.shown(slot).is_some());
        v.turn(slot, None);
        assert!(!v.is_kept(slot) && v.shown(slot).is_none());
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    /// A newly published persistent placed texture view over memory that already has a handle shows the memory's new picture once it is
    /// read, without waiting for `look_over` to notice the write. Repeating an unchanged view keeps the texture that is already there.
    #[test]
    fn a_new_placed_view_over_rewritten_memory_reads_it_again() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        use crate::render::files_tiles::{self as tiles, tests as painted};
        const READS: &str = "Texture2D<float4> of : register(t0); RWByteAddressBuffer o : register(u0);
            [RootSignature(\"DescriptorTable(SRV(t0)), UAV(u0)\")] [numthreads(4, 1, 1)] void main(uint i : SV_DispatchThreadID) {
                uint4 c = uint4(of.Load(int3(i, 3, 0)) * 255.0 + 0.5); o.Store(4 * i, c.x | c.y << 8 | c.z << 16 | c.w << 24); }";
        let Some(gpu) = Gpu::get() else { return };
        // Compile beside the process: `pipelines::tests::compiled` sets its manifest dir, which is a path of another system under cross-builds.
        let dir = std::env::temp_dir().join(format!("hustler_placed_view_{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a temp folder");
        let hlsl = dir.join("read.hlsl");
        let dxil = dir.join("read.dxil");
        std::fs::write(&hlsl, READS).expect("write shader source");
        let dxc = std::env::var_os("DXC").or_else(|| option_env!("DXC").map(Into::into)).unwrap_or_else(|| "dxc".into());
        let run = std::process::Command::new(&dxc)
            .current_dir(&dir)
            .args(["-T", "cs_6_6", "-E", "main", "-Fo"])
            .arg(&dxil)
            .arg(&hlsl)
            .output()
            .expect("start dxc");
        assert!(run.status.success(), "dxc failed: {}", String::from_utf8_lossy(&run.stderr));
        let code = std::fs::read(&dxil).expect("read shader binary");
        let _ = std::fs::remove_dir_all(&dir);

        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let files = Files::new(&gpu.device).expect("the books");
        let v = Views::new(&gpu.device, space.clone(), textures, tables, files.clone()).expect("views");
        let shape = painted::described(3, 256, 256, 1, 9, 28);
        let layout = tiles::layout(&shape).expect("a layout");
        let (a, rows_a) = painted::painted(&layout, 3);
        let (b, rows_b) = painted::painted(&layout, 4);
        let row = |rows: &std::collections::BTreeMap<(u32, u32), Vec<u8>>| rows[&(0, 0)][3 * 4 * 256..][..16].to_vec();
        let mut memory = a.clone();
        let at = memory.as_ptr() as u64;
        let records = vec![0u64; 4 * 128];
        let heap = records.as_ptr() as u64;
        let device = Writer::new(v.clone(), (&raw const heap) as usize);
        let record = |slot: u32| heap + 32 * u64::from(slot);
        let publish = |slot: u32| {
            let mut desc = [0u32; 16];
            (desc[0], desc[1], desc[2], desc[4], desc[5]) = (28, 4, 0x1688, 0, u32::MAX);
            (desc[10], desc[11]) = (at as u32, (at >> 32) as u32);
            device.placed(record(slot), false, &shape, &desc);
            // SAFETY: a record in memory of this test's.
            unsafe { v.published(slot, record(slot)) };
        };
        let out = 20u64 << 30;
        space.hold(out, 4096).expect("held");
        let signature: ID3D12RootSignature = unsafe { gpu.device.CreateRootSignature(0, &code) }.expect("a signature");
        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
            pRootSignature: std::mem::ManuallyDrop::new(Some(signature.clone())),
            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
            ..Default::default()
        };
        // SAFETY: a program of ours with its own signature.
        let state: ID3D12PipelineState = unsafe { gpu.device.CreateComputePipelineState(&desc) }.expect("a pipeline");
        let reads = |slot: u32| -> Vec<u8> {
            // What arrived shows from the next frame's heap on.
            v.frame();
            let (_, heap) = v.acquire().expect("the frame's heap");
            // SAFETY: heaps, views and memory that live until the list has run.
            gpu.run(|l| unsafe {
                v.bind(l, &heap);
                l.SetComputeRootSignature(&signature);
                l.SetPipelineState(&state);
                l.SetComputeRootDescriptorTable(0, heap.card(slot));
                l.SetComputeRootUnorderedAccessView(1, space.va(out));
                l.Dispatch(1, 1, 1);
            });
            let (buffer, at) = space.place(out).expect("memory");
            gpu.read_buffer(buffer, at, 16)
        };
        let shown_tex = |slot: u32| {
            v.keeps[slot as usize % SHARDS].0.lock().unwrap().get(&slot).and_then(|k| match k {
                Keep::File(t) => Some(t.resource() as *const ID3D12Resource as usize),
                _ => None,
            })
        };

        publish(100);
        assert!(v.is_coming(100));
        files.settle();
        assert!(!v.is_coming(100));
        assert_eq!(reads(100), row(&rows_a), "the first view shows picture A");

        // The memory is written again and a new persistent view over it has the same description: it shows B, and the first slot follows.
        files.frame();
        memory.copy_from_slice(&b);
        publish(101);
        assert!(v.is_coming(101), "the new view must wait for the memory to be read again");
        files.settle();
        assert!(!v.is_coming(101) && !v.is_coming(100));
        assert_eq!(reads(101), row(&rows_b), "the new view shows picture B, not A");
        assert_eq!(reads(100), row(&rows_b), "the older slot showing the handle shows B too");

        // In a later frame, the same place written anew with the same view after a write does the same.
        files.frame();
        memory.copy_from_slice(&a);
        publish(100);
        assert!(v.is_coming(100), "a rewritten persistent view must wait for the memory to be read again");
        files.settle();
        assert!(!v.is_coming(100) && !v.is_coming(101));
        assert_eq!(reads(100), row(&rows_a), "rewritten slot shows picture A");
        assert_eq!(reads(101), row(&rows_a), "slot 101 shows picture A too");

        // The same words with unchanged memory again in that frame do not make another texture.
        let before = shown_tex(101);
        publish(101);
        files.settle();
        assert!(!v.is_coming(101));
        assert_eq!(reads(101), row(&rows_a));
        assert_eq!(shown_tex(101), before, "unchanged memory keeps its texture");
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    #[test]
    fn became_ours_indexes_by_what_and_prunes_stale_turns() {
        assert!(size_of::<ShowsShard>() >= 64);
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Arc::new(Space::new(&gpu.device).expect("space"));
        let textures = Arc::new(Textures::new(&gpu.device).expect("textures"));
        let tables = Arc::new(Mapped::new(&gpu.device, WORDS + 65536).expect("tables"));
        let v = Views::new(&gpu.device, space, textures, tables, Files::new(&gpu.device).expect("files")).expect("views");

        let obj = 0x1234_5000usize;
        let addr = 0x2_0000_1000u64;
        // Two slots note the same `obj`, one notes `addr`, and one becomes stale before `became_ours`.
        v.note(10, obj as u64, &NOTHING);
        v.turns[10].fetch_add(1, Relaxed);
        v.note(11, obj as u64, &NOTHING);
        v.turns[11].fetch_add(1, Relaxed);
        v.note(12, addr, &NOTHING);
        v.turns[12].fetch_add(1, Relaxed);
        // Overwrite slot 11 so its previous note is stale (turn advances past noted turn).
        v.turns[11].fetch_add(1, Relaxed);
        // `what == 0` and ring slots are ignored.
        v.note(13, 0, &NOTHING);
        v.note(RING, obj as u64, &NOTHING);

        // Matching `obj` and `addr` rewrites only live slots 10 and 12 (2 total), skipping stale slot 11.
        assert_eq!(v.became_ours(obj, addr), 2);
        // Second call with no new notes finds 0 live entries.
        assert_eq!(v.became_ours(obj, addr), 0);
        // Identical object and address keys are deduplicated and processed once.
        v.note(14, 0x5555, &NOTHING);
        v.turns[14].fetch_add(1, Relaxed);
        assert_eq!(v.became_ours(0x5555, 0x5555), 1);

        // Per-key and per-shard pruning stay bounded when many stale notes accumulate.
        for s in 20..36u32 {
            v.note(s, 0x7777, &NOTHING);
            v.turns[s as usize].fetch_add(2, Relaxed); // immediately stale
        }
        v.note(36, 0x7777, &NOTHING);
        v.turns[36].fetch_add(1, Relaxed);
        assert_eq!(v.became_ours(0x7777, 0), 1);

        let total_shows = |v: &Views| -> usize {
            v.shows.iter().map(|s| s.0.lock().unwrap().values().map(ShowsRow::len).sum::<usize>()).sum()
        };
        let total_keys = |v: &Views| -> usize {
            v.shows.iter().map(|s| s.0.lock().unwrap().len()).sum()
        };
        let total_owners = |v: &Views| -> usize {
            v.show_owners.iter().map(|s| s.0.lock().unwrap().len()).sum()
        };

        // Repeated slot reassignment across 1,024 keys using 256 persistent slots (without `became_ours`)
        // must keep stored entries strictly bounded to 256 and drop emptied old keys (leaving 32 live keys).
        let mut next_slot = 0u32;
        for _pass in 0..2 {
            for i in 0..1024u64 {
                let key = (1u64 << 34) + i * 65536;
                for _ in 0..8 {
                    let slot = 100 + (next_slot % 256);
                    next_slot += 1;
                    v.note(slot, key, &NOTHING);
                    v.turns[slot as usize].fetch_add(1, Relaxed);
                }
            }
        }
        assert_eq!(total_shows(&v), 256);
        assert_eq!(total_keys(&v), 32);
        assert_eq!(total_owners(&v), 256);
        // Retiring all 256 slots to non-file views via `turn(slot, None)` clears both maps completely.
        for slot in 100..356u32 {
            v.turn(slot, None);
        }
        assert_eq!(total_shows(&v), 0);
        assert_eq!(total_keys(&v), 0);
        assert_eq!(total_owners(&v), 0);

        // `in_memory` -> `None` fallback must preserve the fresh note so a subsequent `became_ours` still fires.
        let unlaid_key = 0x5555_1000u64;
        v.note(499, unlaid_key, &NOTHING);
        v.in_memory(499, 0, &[0u32; 14], None);
        assert_eq!(total_shows(&v), 1);
        assert_eq!(v.became_ours(unlaid_key as usize, 0), 1);
        assert_eq!(total_shows(&v), 0);
        assert_eq!(total_owners(&v), 0);

        // Delayed `became_ours(A)` after reassigning a slot from A to B (including when A and B share a shard)
        // must ignore A without disturbing B, and `became_ours(B)` must update the slot once.
        let key_a = 0x4000_0000u64;
        let key_b = (1u64..1024).map(|i| key_a + i * 4096).find(|&k| what_shard(k) == what_shard(key_a)).expect("same-shard key");
        assert_eq!(what_shard(key_a), what_shard(key_b));
        v.note(500, key_a, &NOTHING);
        v.turns[500].fetch_add(1, Relaxed);
        v.note(500, key_b, &NOTHING);
        v.turns[500].fetch_add(1, Relaxed);
        assert_eq!(v.became_ours(key_a as usize, 0), 0);
        assert_eq!(total_shows(&v), 1);
        assert_eq!(v.became_ours(key_b as usize, 0), 1);
        assert_eq!(total_shows(&v), 0);
        assert_eq!(total_owners(&v), 0);

        // Single-key fan-out (>8 slots) promotes to `ShowsRow::Many`, keeps hysteresis at 5, and demotes at 4 -> empty.
        let hot_key = 0x8888_0000u64;
        for slot in 600..664u32 {
            v.note(slot, hot_key, &NOTHING);
            v.turns[slot as usize].fetch_add(1, Relaxed);
        }
        assert!(matches!(v.shows[what_shard(hot_key)].0.lock().unwrap().get(&hot_key), Some(ShowsRow::Many(_))));
        for slot in 605..664u32 {
            v.turn(slot, None);
        }
        assert!(matches!(v.shows[what_shard(hot_key)].0.lock().unwrap().get(&hot_key), Some(ShowsRow::Many(m)) if m.len() == 5));
        v.turn(604, None);
        assert!(matches!(v.shows[what_shard(hot_key)].0.lock().unwrap().get(&hot_key), Some(ShowsRow::Small(rows)) if rows.len() == 4));
        for slot in 600..604u32 {
            v.turn(slot, None);
        }
        assert!(!v.shows[what_shard(hot_key)].0.lock().unwrap().contains_key(&hot_key));
        assert_eq!(total_shows(&v), 0);
        assert_eq!(total_keys(&v), 0);
        assert_eq!(total_owners(&v), 0);

        // Writer::copied skips non-persistent ranges and handles partial tail overlaps cleanly.
        let address = 7u64 << 30;
        let _ = v.space.hold(address, 65536).expect("buffer memory");
        let memory = vec![0u64; 4 * (TITLE as usize + 4)];
        let heap = memory.as_ptr() as u64;
        let writer = Writer::new(v.clone(), (&raw const heap) as usize);
        let src = [0u64; 16];
        writer.constants(src.as_ptr() as u64, address + 64, 64);
        writer.constants(src.as_ptr() as u64 + 32, address + 128, 64);
        let entries_before = v.counts.entries.load(Relaxed);
        // Copy completely outside the persistent heap: 0 entries recorded.
        writer.copied(heap + 32 * u64::from(TITLE), src.as_ptr() as u64, 2);
        assert_eq!(v.counts.entries.load(Relaxed), entries_before);
        // Copy starting at `TITLE - 1` with `count = 2` (tail overlap): processes slot `TITLE - 1` only.
        writer.copied(heap + 32 * u64::from(TITLE - 1), src.as_ptr() as u64, 2);
        assert_eq!(v.counts.entries.load(Relaxed), entries_before + 1);
        assert_eq!(v.va(TITLE - 1), v.space.va(address + 64));

        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }
}
