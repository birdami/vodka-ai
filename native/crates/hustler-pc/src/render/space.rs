// VODKA Continued, 2026-12-31. Retire one completed in-place buffer heap between frames.
// VODKA Continued, 2026-12-26. Read texture rows through an existing CPU buffer during tile retirement.
// VODKA Continued, 2026-12-26. Reuse the granule's block on native buffer registration.
// VODKA Continued, 2026-12-27. Heaps tried for the arena and dropped are not counted any more, after Darner ee2db096 by dude-VIctory-lmao (GPL-3.0-or-later).
// VODKA Continued, 2026-12-26. Take the smallest free short range directly after the tail fills.
// VODKA Continued, 2026-12-26. Record each short alias owner for direct retirement.
// VODKA Continued, 2026-12-26. Adapted from tikD1337, Darner #1237, GPL-3.0-or-later.
// https://git.gtahub.st/TrustNo1/Darner/pulls/1237 at e3c3a52c8ab0b47fc9d4be765072500416adc971
// VODKA Continued, 2026-12-26. Isolate tests sharing the renderer device and counters.
// VODKA Continued, 2026-12-26. Adapted from hungryshark (HungrySharkNet), Darner #1206, GPL-3.0-or-later.
// https://git.gtahub.st/TrustNo1/Darner/pulls/1206 at d0f91604ddd00414ad240f88d6b1d25c5a5cac57 and 1778afb573cc374e8098aec8e16032d9e3d7ea4f
// VODKA Continued, 2026-12-29. Keep cached short addresses in 16-bit granule slots.
// VODKA Continued, 2026-12-31. Include fully idle mirrored heaps in the final unmap check.
//! The title's address space on the card (`docs/PC_RENDER.md`, "Memory").
//!
//! The engine keeps one kind of address for the processor and the graphics chip, does arithmetic on it and stores it in views, tables and
//! root arguments. So the card gets the same space: reserved buffers ("windows") over every address the title can have ([`SPAN`]). A window
//! begins every [`STEP`] and is twice as long, so whatever begins in one and is no longer than a step ends in it; the byte at title address
//! `a` is byte `a % STEP` of window `a / STEP`. Turning an address into the card's is one table entry and one addition.
//!
//! (One buffer over all of it would do without the table, and shaders and address writes take it, but the driver of the card this was
//! written on cuts the offsets of copy commands to 32 bits: a copy from 5 GiB read what lies at 1 GiB. No offset here passes 32 bits.)
//!
//! Card memory stands behind the parts that hold buffers, [`GRANULE`] by granule (the pages the engine's streaming allocator works in),
//! from the first time a buffer lies there ([`Space::hold`]) to a few frames after the last one there went ([`Space::let_go`]). It is
//! memory of the card that the processor writes in place (an upload heap on the card, "resizable BAR"), in heaps of [`HEAP`] bytes that go
//! back to the card some seconds after the last buffer in them went (a thread makes them ahead and lets them go, [`Space::work`]): what the
//! engine writes for the
//! card is copied there once, at the end of its write window, with no staging, no copy list and no order between queues to keep. That is
//! right for the reason it was right on the console: the engine never writes what a list in flight still reads. The engine's block for a
//! frame's small things is that memory itself as far as the engine only writes there ([`Space::arena`]): nothing of it is copied. What it
//! reads there too is ordinary memory, with a copy on the card ([`super::cached`]).
//!
//! What processor and card both use at any time (results the processor reads, memory it writes with no window around it) is the title's own
//! memory on the card too: a buffer of ours lies over it in place ([`Space::show`]), so both see each other's writes as on the console. The
//! card reaches it over the bus, which is for small things. (The driver takes such memory for buffers of their own and not for the windows'
//! tiles; so an address in it leads to the buffer over it.) The title's heaps are sections of Windows', which are opened whole and by their
//! handles: opening memory by its address loses what others write there meanwhile ([`crate::system::pieces`]). But only the granules somebody
//! asked for are the title's from then on, and who asked is kept ([`Wants`]): where nobody needs that memory (any more), a buffer that does not
//! either gets the card's instead ([`Space::hold`]). Else the engine's largest buffers would end up behind the bus, one after the other.
//!
//! The finished programs name constants by a short address, below 2 GiB ([`SHORT`]). Constants that lie higher get a second address there
//! that shows the same memory ([`Space::short`]): addresses nobody else is given, because we take them from the process first. What is
//! shown in place has none, however low it lies: constants there (the engine writes a draw's into heaps of the frame's in its own memory) are
//! copied into memory of ours that has ([`Space::near`]).
//!
//! The card counts a typed view's texels from its buffer's beginning. Texels of three floats begin on any four bytes of the game's buffers,
//! and a window's beginning is no multiple of 12. So the windows can begin one or two granules earlier as well ([`Space::on_twelve`]): a
//! granule is 4 bytes more than a multiple of 12, and one of the three fits.

use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use windows::Win32::Foundation::{E_OUTOFMEMORY, ERROR_COMMITMENT_LIMIT, ERROR_NOT_ENOUGH_MEMORY};
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::System::Memory::*;
use windows::core::{HRESULT, HSTRING, Interface};

use super::cached::Cached;
use super::card;
use super::fast::Map;
use super::files;
use super::mapper::{Mapper, Row};
use super::slow::{self, On};
use super::views::Mapped;
use crate::d3d::err;
use crate::system::pieces;

/// Title addresses lie below this, as all of a program's do. (The title's own heaps lie where Windows puts them: terabytes up.)
pub(crate) const SPAN: u64 = 1 << 47;
/// How far apart the windows begin, and the longest thing that surely lies in one.
pub(crate) const STEP: u64 = 2 << 30;
/// How much is given memory at a time: a tile of the card's.
pub(crate) const GRANULE: u64 = 64 << 10;
/// Granules between the beginnings of two windows.
const PER: u64 = STEP / GRANULE;
/// The size of a heap whose granules are dealt out one by one. Small: one granule in use keeps all of it. (Memory of the card that the processor sees
/// takes 0.3 ms to make and 0.3 more for each MiB.) And no smaller: with 256 KiB a tenth of them had nothing in it instead of a sixth, but the card
/// got its lists up to 60 ms late, for Windows looks after each heap at each of them, and the city lost 5 % of its frames.
const HEAP: u64 = 1 << 20;
/// Frames such a heap stays with nothing in it.
const KEPT: u64 = 300;
/// With fewer free granules than this, heaps are made ahead of need ...
const LOW: usize = (32 << 20) / GRANULE as usize;
/// ... and so many heaps with nothing in them stay for good (No less than [`LOW`], or what goes back is made ahead again at once.)
const SPARE: usize = (48 << 20) / HEAP as usize;

/// [`SPARE`], and no more than [`LOW`] while the card is short of memory.
fn spare() -> usize {
    if card::short() { LOW * GRANULE as usize / HEAP as usize } else { SPARE }
}
/// The most blocks of the title's memory that the card is shown.
const SHOWS: usize = 4096;
/// How much is taken at the most until two kinds of memory lie in a row.
const TRIED: u64 = 3 << 30;
/// Leave this much local memory free while trying speculative arena heaps.
const ARENA_RESERVE: u64 = 64 << 20;
/// The first of them has a size that divides by this.
const ROUND: u64 = 512 << 10;
/// Frames after which no list reads what was let go any more.
const FRAMES: u64 = 6;
/// In [`GranuleSlots::shown`]: nobody needs the title's own memory there (any more).
const LOOSE: u16 = 1 << 15;
/// Likewise: nobody but those who had an address alone ([`Wants::Always`]). A buffer of the card's may take the place of either.
const NAMED: u16 = 1 << 14;
/// What is left of it is the block's number and one.
const BLOCK: u16 = NAMED - 1;
/// Addresses below this have the short form.
pub(crate) const SHORT: u64 = 0x7fff_0000;
/// `MEM_TOP_DOWN`: from the highest free addresses on (low ones are what the title gets for its own 32-bit requests).
const MEM_TOP_DOWN: u32 = 0x10_0000;
/// How much of them we ask for, the first that is to be had.
const SECOND: [u64; 8] = [1 << 30, 768 << 20, 512 << 20, 256 << 20, 128 << 20, 96 << 20, 80 << 20, MIN_SECOND];
/// Startup needs 64 MiB for tables and 8 MiB for view copies. Kept grows on demand.
const MIN_SECOND: u64 = 72 << 20;
const SECOND_FLOOR: u64 = 64 << 20;

/// Whether the processor writes the card's memory in place: where the card can (with Resizable BAR on in the computer's firmware) and a probe
/// `GPU_UPLOAD` heap stays in local VRAM rather than spilling to shared system memory, unless overridden via `LARP_RESIZABLE_BAR=off|force`.
/// Else the card reads what the processor writes over the bus (`Twins` in dedicated VRAM).
pub(crate) fn in_place(device: &ID3D12Device) -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let mut o16 = D3D12_FEATURE_DATA_D3D12_OPTIONS16::default();
        // SAFETY: a plain query into our own structure.
        let asked = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS16, (&raw mut o16).cast(), size_of_val(&o16) as u32) };
        let can = asked.is_ok() && o16.GPUUploadHeapSupported.as_bool();
        let mode = rebar_mode(std::env::var("LARP_RESIZABLE_BAR").ok().as_deref());
        let (use_rebar, reason) = match mode {
            RebarMode::Off => (false, "disabled by LARP_RESIZABLE_BAR"),
            RebarMode::Force => (can, if can { "forced on" } else { "driver reports no GPU_UPLOAD support" }),
            RebarMode::Auto if !can => (false, "driver reports no GPU_UPLOAD support"),
            RebarMode::Auto => match probe_gpu_upload_local(device) {
                ProbeOutcome::BypassedUmaOrSoftware => (true, "UMA or software adapter"),
                ProbeOutcome::Local => (true, "probe stayed in local VRAM"),
                ProbeOutcome::SpilledOrFailed => {
                    tracing::warn!(
                        "PC renderer: Resizable BAR GPU_UPLOAD probe failed or spilled to shared system memory; \
                         using Twins in dedicated VRAM (set LARP_RESIZABLE_BAR=force to override)"
                    );
                    (false, "probe spilled or failed")
                }
                ProbeOutcome::Inconclusive => {
                    tracing::warn!(
                        "PC renderer: Resizable BAR GPU_UPLOAD probe reported zero memory deltas; \
                         keeping GPU_UPLOAD enabled (set LARP_RESIZABLE_BAR=off to disable)"
                    );
                    (true, "probe inconclusive")
                }
                ProbeOutcome::SkippedPressure => (true, "probe skipped due to tight local headroom"),
                ProbeOutcome::SkippedQueryError => (true, "probe skipped due to DXGI query error"),
            },
        };
        tracing::info!(can, mode = ?mode, reason, "PC renderer: Resizable BAR is {}", if use_rebar { "used" } else { "not used" });
        use_rebar
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RebarMode {
    Auto,
    Off,
    Force,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeOutcome {
    BypassedUmaOrSoftware,
    Local,
    SpilledOrFailed,
    Inconclusive,
    SkippedPressure,
    SkippedQueryError,
}

fn rebar_mode(value: Option<&str>) -> RebarMode {
    let Some(v) = value else { return RebarMode::Auto };
    let lower = v.trim().to_ascii_lowercase();
    if turned_off(&lower) {
        RebarMode::Off
    } else if matches!(lower.as_str(), "force" | "forced") {
        RebarMode::Force
    } else {
        RebarMode::Auto
    }
}

fn turned_off(value: &str) -> bool {
    matches!(value.trim().to_ascii_lowercase().as_str(), "off" | "0" | "false" | "no")
}

/// UMA APUs/iGPUs and WARP software adapters share physical RAM with no PCIe BAR1 aperture,
/// so running the discrete BAR1 spill probe there can falsely force Twins and double RAM use.
fn should_bypass_bar1_probe(is_uma: bool, is_software: bool) -> bool {
    is_uma || is_software
}

/// Classifies a mapped and touched temporary `GPU_UPLOAD` probe heap by DXGI usage deltas.
/// Zero deltas on both segments are treated as `Inconclusive` (lazy accounting) rather than
/// a confirmed spill.
fn classify_gpu_upload_probe(probe_bytes: u64, create_and_map_ok: bool, local_delta: u64, nonlocal_delta: u64) -> ProbeOutcome {
    if !create_and_map_ok || probe_bytes == 0 {
        return ProbeOutcome::SpilledOrFailed;
    }
    if nonlocal_delta > probe_bytes / 4 {
        return ProbeOutcome::SpilledOrFailed;
    }
    if local_delta >= probe_bytes / 2 {
        return ProbeOutcome::Local;
    }
    if local_delta == 0 && nonlocal_delta == 0 {
        return ProbeOutcome::Inconclusive;
    }
    ProbeOutcome::SpilledOrFailed
}

/// Choose probe size strictly larger than a 256 MiB non-ReBAR aperture even on 4 GiB dGPUs.
fn gpu_upload_probe_size(system_budget: u64) -> u64 {
    if system_budget >= 4 << 30 { 512 << 20 } else { 320 << 20 }
}

/// Admits the probe only if `effective_budget` (after `LARP_CARD_BUDGET_MB`) leaves at least
/// twice the probe size free. Sizing stays based on raw `system_budget`.
fn gpu_upload_probe_admitted(system_budget: u64, effective_budget: u64, local_used: u64) -> Option<u64> {
    let probe = gpu_upload_probe_size(system_budget);
    let free = effective_budget.saturating_sub(local_used);
    (free >= probe.saturating_mul(2)).then_some(probe)
}

fn probe_gpu_upload_local(device: &ID3D12Device) -> ProbeOutcome {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory2, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_CREATE_FACTORY_FLAGS, DXGI_MEMORY_SEGMENT_GROUP_LOCAL,
        DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL, DXGI_QUERY_VIDEO_MEMORY_INFO, IDXGIAdapter3, IDXGIFactory4,
    };
    let mut arch = D3D12_FEATURE_DATA_ARCHITECTURE1::default();
    // SAFETY: plain feature query into our own structure.
    let is_uma = unsafe { device.CheckFeatureSupport(D3D12_FEATURE_ARCHITECTURE1, (&raw mut arch).cast(), size_of_val(&arch) as u32) }.is_ok()
        && arch.UMA.as_bool();
    let query = |adapter: &IDXGIAdapter3, seg| -> Result<DXGI_QUERY_VIDEO_MEMORY_INFO, String> {
        let mut info = DXGI_QUERY_VIDEO_MEMORY_INFO::default();
        // SAFETY: plain DXGI memory info query on the device's own adapter.
        unsafe { adapter.QueryVideoMemoryInfo(0, seg, &mut info) }.map_err(|e| e.to_string())?;
        Ok(info)
    };
    // SAFETY: plain DXGI lookup matching `device`'s LUID.
    let adapter: IDXGIAdapter3 = match unsafe {
        CreateDXGIFactory2::<IDXGIFactory4>(DXGI_CREATE_FACTORY_FLAGS(0))
            .and_then(|factory| factory.EnumAdapterByLuid(device.GetAdapterLuid()))
    } {
        Ok(a) => a,
        Err(e) => {
            if should_bypass_bar1_probe(is_uma, false) {
                tracing::info!("PC renderer: GPU_UPLOAD residency probe bypassed (UMA adapter)");
                return ProbeOutcome::BypassedUmaOrSoftware;
            }
            tracing::debug!(error = %e, "PC renderer: GPU_UPLOAD residency probe skipped (adapter lookup failed)");
            return ProbeOutcome::SkippedQueryError;
        }
    };
    // SAFETY: plain adapter description query.
    let is_software = unsafe { adapter.GetDesc1() }
        .is_ok_and(|d| (d.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0);
    if should_bypass_bar1_probe(is_uma, is_software) {
        tracing::info!(is_uma, is_software, "PC renderer: GPU_UPLOAD residency probe bypassed (UMA or software adapter)");
        return ProbeOutcome::BypassedUmaOrSoftware;
    }
    let (before_local, before_nonlocal) = match (
        query(&adapter, DXGI_MEMORY_SEGMENT_GROUP_LOCAL),
        query(&adapter, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL),
    ) {
        (Ok(l), Ok(nl)) => (l, nl),
        (l, nl) => {
            tracing::debug!(local_ok = l.is_ok(), nonlocal_ok = nl.is_ok(), "PC renderer: GPU_UPLOAD residency probe skipped (DXGI query failed)");
            return ProbeOutcome::SkippedQueryError;
        }
    };
    let system_budget = before_local.Budget;
    let effective_budget = card::local_budget(system_budget);
    let Some(probe_bytes) = gpu_upload_probe_admitted(system_budget, effective_budget, before_local.CurrentUsage) else {
        tracing::info!(
            system_budget_mb = system_budget >> 20,
            effective_budget_mb = effective_budget >> 20,
            used_mb = before_local.CurrentUsage >> 20,
            "PC renderer: GPU_UPLOAD residency probe skipped (insufficient effective local headroom)"
        );
        return ProbeOutcome::SkippedPressure;
    };
    let heap_desc = D3D12_HEAP_DESC {
        SizeInBytes: probe_bytes,
        Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() },
        Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | D3D12_HEAP_FLAG_CREATE_NOT_ZEROED,
    };
    let buf_desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
        Width: probe_bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: temporary probe heap, dropped before returning.
    let created_heap = unsafe { device.CreateHeap(&heap_desc, &mut heap) };
    let (create_and_map_ok, local_delta, nonlocal_delta) = match (created_heap, heap) {
        (Ok(()), Some(heap)) => {
            let mut res: Option<ID3D12Resource> = None;
            // SAFETY: placed buffer matches `heap`'s size and flags; dropped before `heap`.
            let created_res = unsafe { device.CreatePlacedResource(&heap, 0, &buf_desc, D3D12_RESOURCE_STATE_COMMON, None, &mut res) };
            match (created_res, res) {
                (Ok(()), Some(res)) => {
                    let read_none = D3D12_RANGE { Begin: 0, End: 0 };
                    let mut ptr: *mut std::ffi::c_void = std::ptr::null_mut();
                    // SAFETY: temporary buffer mapped strictly on this thread, touched, then unmapped.
                    let mapped = unsafe { res.Map(0, Some(&read_none), Some(&mut ptr)) };
                    if mapped.is_ok() && !ptr.is_null() {
                        const STRIDE: u64 = 4 << 20;
                        let base = ptr.cast::<u8>();
                        let mut off = 0u64;
                        while off < probe_bytes {
                            // SAFETY: `off < probe_bytes` within mapped buffer.
                            unsafe { std::ptr::write_volatile(base.add(off as usize), 0x5A) };
                            off = off.saturating_add(STRIDE);
                        }
                        if probe_bytes > 0 {
                            // SAFETY: last byte is inside the mapped buffer.
                            unsafe { std::ptr::write_volatile(base.add((probe_bytes - 1) as usize), 0xA5) };
                        }
                        let after_local = query(&adapter, DXGI_MEMORY_SEGMENT_GROUP_LOCAL);
                        let after_nonlocal = query(&adapter, DXGI_MEMORY_SEGMENT_GROUP_NON_LOCAL);
                        // SAFETY: balanced with `Map` above while `res` is still alive.
                        unsafe { res.Unmap(0, None) };
                        drop(res);
                        drop(heap);
                        match (after_local, after_nonlocal) {
                            (Ok(al), Ok(anl)) => (
                                true,
                                al.CurrentUsage.saturating_sub(before_local.CurrentUsage),
                                anl.CurrentUsage.saturating_sub(before_nonlocal.CurrentUsage),
                            ),
                            _ => {
                                tracing::debug!("PC renderer: GPU_UPLOAD residency probe skipped (post-map DXGI query failed)");
                                return ProbeOutcome::SkippedQueryError;
                            }
                        }
                    } else {
                        tracing::warn!(hresult = ?mapped.err(), probe_mb = probe_bytes >> 20, "PC renderer: GPU_UPLOAD probe Map failed");
                        drop(res);
                        drop(heap);
                        (false, 0, 0)
                    }
                }
                (res_status, _) => {
                    tracing::warn!(hresult = ?res_status.err(), probe_mb = probe_bytes >> 20, "PC renderer: GPU_UPLOAD probe CreatePlacedResource failed");
                    drop(heap);
                    (false, 0, 0)
                }
            }
        }
        (heap_status, _) => {
            tracing::warn!(hresult = ?heap_status.err(), probe_mb = probe_bytes >> 20, "PC renderer: GPU_UPLOAD probe CreateHeap failed");
            (false, 0, 0)
        }
    };
    let outcome = classify_gpu_upload_probe(probe_bytes, create_and_map_ok, local_delta, nonlocal_delta);
    tracing::info!(
        system_budget_mb = system_budget >> 20,
        effective_budget_mb = effective_budget >> 20,
        used_mb = before_local.CurrentUsage >> 20,
        probe_mb = probe_bytes >> 20,
        create_and_map_ok,
        local_delta_mb = local_delta >> 20,
        nonlocal_delta_mb = nonlocal_delta >> 20,
        outcome = ?outcome,
        "PC renderer: GPU_UPLOAD residency probe"
    );
    outcome
}

/// Memory of the card that the processor writes in place, or ordinary memory it writes combined where it cannot.
pub(crate) fn upload(device: &ID3D12Device) -> D3D12_HEAP_PROPERTIES {
    if in_place(device) {
        D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_GPU_UPLOAD, ..Default::default() }
    } else {
        D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_COMBINE,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        }
    }
}

const TILES: u32 = (HEAP / GRANULE) as u32;
const ALL_TILES: u64 = if TILES == 64 { u64::MAX } else { (1u64 << TILES) - 1 };
const _: () = assert!(TILES > 0 && TILES <= 64);

struct Heap {
    heap: ID3D12Heap,
    bytes: u64,
    // VODKA Continued, 2026-12-28. Charge local backing once, including
    // heaps kept for an in-flight mapping. L0 and the host twin are RAM.
    _local: Option<card::local::Allocation>,
    /// Kept: its mapping is where the processor writes.
    _whole: ID3D12Resource,
    cpu: usize,
    /// The heap lies on the card alone, and `cpu` is in its twin there ([`super::twins`]).
    twin: Option<Arc<Mapper>>,
    /// The heap resides in local card memory rather than `L0` system memory.
    on_card: bool,
}

impl Drop for Heap {
    fn drop(&mut self) {
        if let Some(twins) = self.twin.as_ref().and_then(|m| m.twins.as_ref()) {
            twins.gone(self.cpu);
        }
    }
}

/// A heap by its number.
struct Tiles {
    /// (Gone when nothing was in it for a while.)
    heap: Option<Heap>,
    /// How many of its tiles are dealt out.
    used: u32,
    /// Bitmask of free tiles in a dealt heap (0 for a whole or retired heap).
    free_mask: u64,
    /// Frame when this heap last became idle (`u64::MAX` before first use).
    idle_at: u64,
    /// Entries for this heap still in the empty queue, including stale ones.
    queued: usize,
    /// For each tile the places in the windows it was mapped to; some show another one by now. None for a heap that is somebody's as a whole:
    /// that stays for good.
    shows: Vec<Vec<Place>>,
}

impl Tiles {
    fn whole(heap: Heap) -> Tiles {
        Tiles { heap: Some(heap), used: 0, free_mask: 0, idle_at: 0, queued: 0, shows: Vec::new() }
    }
    fn dealt(heap: Heap) -> Tiles {
        Tiles { heap: Some(heap), used: 0, free_mask: ALL_TILES, idle_at: u64::MAX, queued: 0, shows: vec![Vec::new(); TILES as usize] }
    }
    fn emptied(&mut self, now: u64, n: u32) -> (u64, u32, Instant) {
        self.queued += 1;
        (now, n, Instant::now())
    }
    fn there(&self) -> &Heap {
        self.heap.as_ref().expect("a heap something lies in is there")
    }
}

/// Free tiles across all dealt heaps, bucketed by occupancy so allocations pack into the fullest
/// active heap first and wake idle heaps only when every active heap is full.
struct FreeTiles {
    tiles: usize,
    partial: [BTreeSet<u32>; TILES as usize],
    idle: BTreeSet<(u64, std::cmp::Reverse<u32>)>,
}

impl FreeTiles {
    fn new() -> Self {
        Self { tiles: 0, partial: std::array::from_fn(|_| BTreeSet::new()), idle: BTreeSet::new() }
    }

    fn len(&self) -> usize {
        self.tiles
    }

    fn is_empty(&self) -> bool {
        self.tiles == 0
    }

    fn add_heap(&mut self, n: u32) {
        let inserted = self.idle.insert((u64::MAX, std::cmp::Reverse(n)));
        debug_assert!(inserted);
        self.tiles += TILES as usize;
    }

    fn take(&mut self, heaps: &mut [Tiles]) -> Option<(u32, u32)> {
        let n = (1..TILES as usize)
            .rev()
            .find_map(|u| self.partial[u].pop_first())
            .or_else(|| self.idle.pop_last().map(|(_, std::cmp::Reverse(n))| n))?;
        let h = &mut heaps[n as usize];
        debug_assert!(h.free_mask != 0 && h.used < TILES);
        let t = h.free_mask.trailing_zeros();
        h.free_mask &= !(1u64 << t);
        h.used += 1;
        if h.used < TILES {
            self.partial[h.used as usize].insert(n);
        }
        self.tiles -= 1;
        Some((n, t))
    }

    fn give(&mut self, heaps: &mut [Tiles], (n, t): (u32, u32), now: u64) -> bool {
        let h = &mut heaps[n as usize];
        let bit = 1u64 << t;
        debug_assert!(h.used > 0 && h.free_mask & bit == 0);
        if h.used < TILES {
            let removed = self.partial[h.used as usize].remove(&n);
            debug_assert!(removed);
        }
        h.free_mask |= bit;
        h.used -= 1;
        self.tiles += 1;
        if h.used == 0 {
            h.idle_at = now;
            self.idle.insert((now, std::cmp::Reverse(n)));
            true
        } else {
            self.partial[h.used as usize].insert(n);
            false
        }
    }

    fn remove_heap(&mut self, n: u32, tiles: &mut Tiles) {
        debug_assert_eq!(tiles.used, 0);
        if self.idle.remove(&(tiles.idle_at, std::cmp::Reverse(n))) {
            self.tiles -= tiles.free_mask.count_ones() as usize;
        }
        tiles.free_mask = 0;
    }
}

/// A granule of a window: its step, how many granules the window begins earlier, and the number in it.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
struct Place(u64);

impl Place {
    fn new(step: u32, earlier: u8, granule: u32) -> Place {
        // window_from has already checked the step. Keep every bit of the granule.
        const _: () = assert!(SPAN / STEP <= 1 << 24);
        debug_assert!(u64::from(step) < SPAN / STEP);
        Place((u64::from(step) << 40) | (u64::from(earlier) << 32) | u64::from(granule))
    }

    fn window(self) -> (u32, u8) {
        ((self.0 >> 40) as u32, (self.0 >> 32) as u8)
    }

    fn granule(self) -> u32 {
        self.0 as u32
    }
}

/// Contiguous CPU-only ordinary memory allocated at `a.cpu + card` via `VirtualAlloc`.
struct VirtualMem(*mut std::ffi::c_void);

// SAFETY: process-owned committed virtual memory whose lifetime is tied to `Arena`.
unsafe impl Send for VirtualMem {}
// SAFETY: as above.
unsafe impl Sync for VirtualMem {}

impl Drop for VirtualMem {
    fn drop(&mut self) {
        // SAFETY: base pointer returned by `VirtualAlloc(..., MEM_RESERVE | MEM_COMMIT, ...)`.
        let _ = unsafe { VirtualFree(self.0, 0, MEM_RELEASE) };
    }
}

/// The block the engine writes its frames' data into, in one piece for the processor: the arena, and the frame heaps behind it.
struct Arena {
    /// Where the processor sees it.
    cpu: u64,
    /// Its title address, and its length.
    address: u64,
    len: u64,
    /// How much from its beginning on holds constants, and the address of that below [`SHORT`] (0: none).
    named: u64,
    short: u64,
    /// How much from its beginning on is memory of the card, which the processor writes in place.
    on_card: u64,
    /// The rest, which the processor reads too. (Declared before `_ordinary` so `Cached` drops first.)
    cached: Option<Cached>,
    /// Contiguous CPU-only ordinary tail placed behind the card heap via `VirtualAlloc`, when used.
    _ordinary: Option<VirtualMem>,
}

/// Retired addresses and the unused tail, in granules. A fragmented reservation can have
/// thousands of gaps. Find the shortest fit without walking all of them under the backing lock.
struct ShortRanges {
    /// Keep the free tail out of the tree so linear growth and rollback need no tree changes.
    tail: u32,
    by_size: BTreeSet<(u32, u32)>, // (length, start) of holes before the tail
    /// Each hole marks both ends with its length. All other entries are zero.
    /// Even the largest reservation needs just 64 KiB for these marks.
    ends: Box<[u32]>,
}

impl ShortRanges {
    fn new(granules: u32) -> Self {
        Self { tail: 0, by_size: BTreeSet::new(), ends: vec![0; granules as usize].into_boxed_slice() }
    }

    fn insert(&mut self, at: u32, len: u32) {
        self.ends[at as usize] = len;
        self.ends[(at + len - 1) as usize] = len;
        self.by_size.insert((len, at));
    }

    fn remove(&mut self, at: u32, len: u32) {
        self.by_size.remove(&(len, at));
        self.clear_marks(at, len);
    }

    fn clear_marks(&mut self, at: u32, len: u32) {
        self.ends[at as usize] = 0;
        self.ends[(at + len - 1) as usize] = 0;
    }

    fn take_tail(&mut self, count: u32) -> Option<u32> {
        let at = self.tail;
        if count > self.ends.len() as u32 - at {
            return None;
        }
        self.tail += count;
        Some(at)
    }

    fn take(&mut self, count: u32) -> Option<u32> {
        if count == 0 {
            return None;
        }
        if self.by_size.is_empty() {
            return self.take_tail(count);
        }
        let remaining = self.ends.len() as u32 - self.tail;
        let (len, at) = if count == 1 && remaining == 0 {
            // Every gap fits and there is no tail to beat it. Take the first in one tree walk.
            self.by_size.pop_first()?
        } else {
            let hole = self.by_size.range((count, 0)..).next().copied();
            if remaining >= count && hole.is_none_or(|(len, _)| remaining < len) {
                return self.take_tail(count);
            }
            let best = hole?;
            self.by_size.remove(&best);
            best
        };
        self.clear_marks(at, len);
        if len > count {
            self.insert(at + count, len - count);
        }
        Some(at)
    }

    fn give(&mut self, at: u32, count: u32) {
        let end = at + count;
        let left = if at == 0 { 0 } else { self.ends[at as usize - 1] };
        if left != 0 {
            self.remove(at - left, left);
        }
        if end == self.tail {
            self.tail = at - left;
            return;
        }
        let right = self.ends[end as usize];
        if right != 0 {
            self.remove(end, right);
        }
        self.insert(at - left, left + count + right);
    }
}

/// One granule of an alias. Its index and length identify the owner in [`Second::of`]
/// without searching all live aliases when this granule retires.
struct Alias {
    slot: u16,
    index: u16,
    count: u16,
}

/// Second addresses, below [`SHORT`].
struct Second {
    /// Our stretch of addresses: its beginning and its granules.
    from: u64,
    granules: u32,
    /// The first of them for some granules in a row (the first one's number and how many).
    of: Map<(u64, u32), u32>,
    /// All of them that show a granule.
    at: Map<u64, Vec<Alias>>,
    /// Contiguous runs in granules, shared by aliases and permanent copies.
    free: ShortRanges,
}

struct Backing {
    second: Option<Second>,
    heaps: Vec<Tiles>,
    /// Numbers of heaps that are gone.
    vacant: BTreeSet<u32>,
    /// Heaps whose last granule went, in which frame and when.
    empty: VecDeque<(u64, u32, Instant)>,
    /// Heaps nothing leads to any more once the queue has come so far.
    gone: VecDeque<(u64, Heap)>,
    /// Number removed from the front. Distinguishes successive heaps with the same ticket.
    first: u64,
    /// What each place in the windows shows that was ever mapped: heap and tile.
    shown: Map<Place, (u32, u32)>,
    /// Tiles with nothing in them, grouped by heap occupancy.
    free: FreeTiles,
    /// Where each granule's memory lies.
    places: Map<u64, (u32, u32)>,
    /// How many hold each granule that somebody holds.
    held: Map<u64, u32>,
    /// How many need the title's own memory in each granule that somebody needs it in ([`Wants`]).
    meant: Map<u64, Meant>,
    /// Granules the last holder left, and in which frame.
    leaving: VecDeque<(u64, u64)>,
    /// In which frame each of those was left the last time.
    left: Map<u64, u64>,
}

/// Who needs the title's own memory in a granule.
#[derive(Default)]
struct Meant {
    /// How many buffers that processor and card both use lie in it.
    buffers: u32,
    named: Option<Named>,
}

/// Bytes of a granule that were named by an address alone.
struct Named {
    who: &'static str,
    /// The first of them in the granule, and the one behind the last.
    from: u32,
    to: u32,
    /// The frame it began in.
    frame: u64,
}

/// Why somebody has the title's own memory shown in place.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Wants {
    /// Somebody (by this name) has only an address, of which nobody said what lies there: processor and card both use it, until a buffer of the
    /// card's alone is announced over it.
    Always(&'static str),
    /// A buffer that both use lies there, until [`Space::no_longer`].
    Buffer,
    /// Nobody said what lies there. A buffer may, soon.
    Perhaps,
}

/// `LARP_PC_RENDER_SPACE=1`: the log has every address that is named without a buffer, and every buffer that lies with others.
fn says() -> bool {
    static SAYS: OnceLock<bool> = OnceLock::new();
    *SAYS.get_or_init(|| std::env::var_os("LARP_PC_RENDER_SPACE").is_some_and(|v| v == "1"))
}

/// Tiles in a row, in a window and in a heap.
#[derive(Clone, Copy)]
struct Run {
    window: u64,
    /// The window begins so many granules before its step (nearly always none).
    earlier: u32,
    to: u32,
    heap: u32,
    from: u32,
    tiles: u32,
}

/// Tiles to be mapped, those in a row as one.
#[derive(Default)]
struct Runs(Vec<Run>);

impl Runs {
    fn add(&mut self, window: u64, earlier: u32, to: u32, (heap, from): (u32, u32)) {
        match self.0.last_mut() {
            Some(r) if (r.window, r.earlier, r.heap) == (window, earlier, heap) && r.to + r.tiles == to && r.from + r.tiles == from => r.tiles += 1,
            _ => self.0.push(Run { window, earlier, to, heap, from, tiles: 1 }),
        }
    }
}

struct Window {
    resource: ID3D12Resource,
    va: u64,
}

/// What is known of the granules from one window's beginning to the next one's. Made when the first of them is used.
struct Part {
    window: OnceLock<Window>,
    /// The same that begin one and two granules earlier, for views of 12-byte texels.
    earlier: [OnceLock<Window>; 2],
    /// In which of those each granule is shown: its own step's (bits 0 and 1), the step's before (bits 2 and 3). It stays so when its memory
    /// goes: the next one's is shown there too.
    in_earlier: Box<[AtomicU8]>,
    /// The processor's address of the memory behind each granule (0: none yet, or not yet mapped in the granule's own window).
    granules: Box<[AtomicUsize]>,
    /// Whether the window before the granule's own has it too (in its second half: something that crosses the seam lies there).
    also_before: Box<[AtomicBool]>,
    slots: Box<[GranuleSlots]>,
    /// How often each granule was written, or got other memory.
    written: Box<[AtomicU32]>,
}

#[derive(Default)]
struct GranuleSlots {
    /// The block of the title's memory shown here (its number and one, and [`LOOSE`] or [`NAMED`]; 0: none).
    shown: AtomicU16,
    /// The granule's own second address, as [`Second::of`] has it (its number and one; 0: none).
    second: AtomicU16,
}

/// A buffer over a block of the title's own memory.
struct Shown {
    resource: ID3D12Resource,
    va: u64,
    from: u64,
    to: u64,
    /// The same without its first granule, and without the first two, for views of 12-byte texels.
    later: [OnceLock<ID3D12Resource>; 2],
    heap: ID3D12Heap,
    flags: D3D12_RESOURCE_FLAGS,
    /// No earlier block overlaps this one, even partly.
    first: bool,
}

/// A later block can span an older, smaller one. Preserve the first covering block in that case.
fn covering(address: u64, end: u64, blocks: usize, tag: impl FnOnce() -> u16, block: impl Fn(usize) -> (u64, u64, bool)) -> Result<usize, (u64, u64)> {
    // Keep the short linear search for a handful of blocks.
    if blocks > 4
        && let Some(n) = usize::from(tag() & BLOCK).checked_sub(1)
        && n < blocks
    {
        let (from, to, first) = block(n);
        if first && from <= address && end <= to {
            return Ok(n);
        }
    }
    // On a miss these bounds exclude all earlier blocks. A partial overlap leaves no room for the request.
    let (mut left, mut right) = (0, u64::MAX);
    for n in 0..blocks {
        let (from, to, _) = block(n);
        if from > address {
            right = right.min(from);
        } else if to < end {
            left = left.max(to);
        } else {
            return Ok(n);
        }
    }
    Err((left, right))
}

/// See the module.
pub(crate) struct Space {
    device: ID3D12Device,
    /// One for every [`STEP`] of the span.
    parts: Box<[OnceLock<Box<Part>>]>,
    shown: Box<[OnceLock<Shown>]>,
    backing: Mutex<Backing>,
    mapper: Arc<Mapper>,
    /// Somebody is in [`Space::work`], and is to look at the books.
    worker: AtomicBool,
    /// Hint only. Check the detached queue under the backing lock.
    retiring: AtomicBool,
    called: Condvar,
    /// Where the stretch of second addresses begins (0: there is none).
    second_from: u64,
    frame: AtomicU64,
    arena: OnceLock<Arena>,
    pub(crate) counts: Counts,
}

// Charge a direct write once, including a prefix completed before a
// later granule failed to get backing.
struct Direct<'a> {
    bytes: u64,
    total: &'a AtomicU64,
}

impl Drop for Direct<'_> {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.total.fetch_add(self.bytes, Relaxed);
        }
    }
}

/// Since the start.
#[derive(Default)]
pub(crate) struct Counts {
    pub(super) buffers: card::local::Counter,
    pub(super) bindings: card::local::Counter,
    pub(crate) backed: AtomicU64,
    pub(crate) given_back: AtomicU64,
    /// Bytes in heaps now, and at the most.
    pub(crate) heaps: AtomicU64,
    pub(crate) heaps_most: AtomicU64,
    pub(crate) heaps_gone: AtomicU64,
    /// Heaps made ahead, and by whoever needed one at once.
    pub(crate) ahead: AtomicU64,
    pub(crate) at_once: AtomicU64,
    pub(crate) mappings: AtomicU64,
    pub(crate) mapping_us: AtomicU64,
    /// Granules a second window has too.
    pub(crate) over_seams: AtomicU64,
    pub(crate) writes: AtomicU64,
    pub(crate) written: AtomicU64,
    /// Only actual CPU copies outside the mirrored and coalesced paths.
    copied: AtomicU64,
    /// Addresses that lie past the span (nothing was done for them).
    pub(crate) outside: AtomicU64,
    /// Blocks of the title's own memory shown to the card, their bytes, and requests that did not work.
    pub(crate) shows: AtomicU64,
    pub(crate) shown: AtomicU64,
    pub(crate) not_shown: AtomicU64,
    /// Granules shown in place that got memory of the card instead.
    pub(crate) instead: AtomicU64,
    /// Buffers of the card's alone that lie in the title's own memory, because something needs that in the same 64 KiB.
    pub(crate) with_others: AtomicU64,
    /// Blocks that came from somewhere else than the title's heaps.
    pub(crate) by_address: AtomicU64,
    /// Granules with a second address now, and constants that got none.
    pub(crate) second: AtomicU64,
    pub(crate) no_second: AtomicU64,
    /// Granules seen from a window that begins earlier.
    pub(crate) earlier: AtomicU64,
}

// SAFETY: D3D12 objects are free-threaded; the rest is atomics and a mutex.
unsafe impl Send for Space {}
// SAFETY: as above.
unsafe impl Sync for Space {}

pub(super) fn buffer_desc(bytes: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
    }
}

/// Takes a stretch of low addresses out of the process: nobody else is given them as long as it lives.
fn second() -> Option<Second> {
    // Leave the lowest addresses for the title's 32-bit requests when possible.
    for (floor, flags) in [(256 << 20, MEM_TOP_DOWN), (SECOND_FLOOR, MEM_TOP_DOWN), (SECOND_FLOOR, 0)] {
        for bytes in SECOND {
            let mut within =
                MEM_ADDRESS_REQUIREMENTS { LowestStartingAddress: floor as *mut _, HighestEndingAddress: (SHORT - 1) as *mut _, Alignment: 0 };
            let mut parameter = MEM_EXTENDED_PARAMETER::default();
            parameter.Anonymous1._bitfield = MemExtendedParameterAddressRequirements.0 as u64;
            parameter.Anonymous2.Pointer = (&raw mut within).cast();
            // SAFETY: a plain reservation. The parameters live for the call.
            let at = unsafe {
                VirtualAlloc2(None, None, bytes as usize, MEM_RESERVE | VIRTUAL_ALLOCATION_TYPE(flags), PAGE_NOACCESS.0, Some(&mut [parameter]))
            } as u64;
            if at != 0 {
                return Some(reserved_second(at, bytes));
            }
        }
    }

    // Try an exact address without extended allocation parameters.
    let mut cursor = SECOND_FLOOR;
    let regions = std::iter::from_fn(|| {
        if cursor >= SHORT {
            return None;
        }
        let mut m = MEMORY_BASIC_INFORMATION::default();
        // SAFETY: only queries the mapping. The output buffer holds one full record.
        if unsafe { VirtualQuery(Some(cursor as *const _), &mut m, size_of_val(&m)) } == 0 {
            return None;
        }
        let base = m.BaseAddress as u64;
        let end = base.checked_add(m.RegionSize as u64)?;
        if end <= cursor {
            return None;
        }
        cursor = end;
        Some((base, end, m.State))
    });
    let (from, bytes) = largest_second_gap(regions);
    if bytes >= MIN_SECOND {
        // SAFETY: reserve only. If another thread took the gap, the reservation fails.
        let at = unsafe { VirtualAlloc(Some(from as *const _), bytes as usize, MEM_RESERVE, PAGE_NOACCESS) } as u64;
        if at != 0 {
            return Some(reserved_second(at, bytes));
        }
    }
    tracing::warn!("space: no low addresses reserved, largest aligned free gap below 2 GiB was {} MiB", bytes >> 20);
    None
}

fn reserved_second(at: u64, bytes: u64) -> Second {
    if bytes < 128 << 20 || at < 256 << 20 {
        tracing::warn!("space: reserved {} MiB of low addresses at {at:#x} using the fallback", bytes >> 20);
    }
    Second::new(at, (bytes / GRANULE) as u32)
}

/// Keep the largest aligned gap even when too small, so the failure reports what was available.
fn largest_second_gap(regions: impl IntoIterator<Item = (u64, u64, VIRTUAL_ALLOCATION_TYPE)>) -> (u64, u64) {
    let mut best = (0, 0);
    for (base, end, state) in regions {
        if state != MEM_FREE || base >= SHORT {
            continue;
        }
        let from = base.max(SECOND_FLOOR).next_multiple_of(GRANULE);
        let bytes = (end.min(SHORT) / GRANULE * GRANULE).saturating_sub(from);
        if bytes > best.1 {
            best = (from, bytes);
        }
    }
    best
}

impl Drop for Space {
    fn drop(&mut self) {
        self.mapper.settle();
    }
}

impl Drop for Second {
    fn drop(&mut self) {
        if self.from == 0 {
            return;
        }
        // SAFETY: our own reservation, with nothing committed in it.
        let _ = unsafe { VirtualFree(self.from as *mut _, 0, MEM_RELEASE) };
    }
}

impl Second {
    fn new(from: u64, granules: u32) -> Self {
        // Even the entire address space below SHORT fits in 16-bit granule offsets.
        assert!(u16::try_from(granules).is_ok());
        Self {
            from,
            granules,
            of: Map::default(),
            at: Map::default(),
            free: ShortRanges::new(granules),
        }
    }

    /// Zero means uncached. Even the last slot plus one fits by the bound in `new`.
    fn cached_slot(slot: u32) -> u16 {
        u16::try_from(slot + 1).expect("a slot in the short reservation")
    }

    fn permanent(&mut self, count: u64) -> Option<u32> {
        self.free.take(count.try_into().ok()?)
    }

    fn name(&mut self, first: u64, count: u32) -> Option<u32> {
        let n = self.free.take(count)?;
        self.of.insert((first, count), n);
        for k in 0..count {
            // take succeeded, so the length, index and last slot all fit in the reservation.
            let alias = Alias { slot: (n + k) as u16, index: k as u16, count: count as u16 };
            self.at.entry(first + u64::from(k)).or_default().push(alias);
        }
        Some(n)
    }

    /// The memory behind a granule is gone: so are the second addresses with it. How many granules of them.
    fn forget(&mut self, granule: u64) -> u64 {
        let Some(aliases) = self.at.remove(&granule) else { return 0 };
        let mut gone = 0;
        for alias in aliases.into_iter().rev() {
            let first = granule - u64::from(alias.index);
            let count = u32::from(alias.count);
            let Some(from) = self.of.remove(&(first, count)) else { continue };
            debug_assert_eq!(from + u32::from(alias.index), u32::from(alias.slot));
            self.free.give(from, count);
            for (k, g) in (first..first + u64::from(count)).enumerate() {
                if g == granule {
                    continue;
                }
                if let Some(all) = self.at.get_mut(&g) {
                    all.retain(|m| u32::from(m.slot) != from + k as u32);
                    if all.is_empty() {
                        self.at.remove(&g);
                    }
                }
            }
            gone += u64::from(count);
        }
        gone
    }
}

/// Finds indices `(card_idx, own_idx)` of any two heaps whose CPU mappings are
/// contiguous (`cpu(&owns[own_idx]) == cpu(&cards[card_idx]) + card`),
/// covering bottom-up, top-down, and gap-filling OS virtual-address allocators alike.
fn find_contiguous_pair<T>(cards: &[T], owns: &[T], card: usize, cpu: impl Fn(&T) -> usize) -> Option<(usize, usize)> {
    for (ci, a) in cards.iter().enumerate() {
        let Some(want) = cpu(a).checked_add(card) else { continue };
        if let Some(oi) = owns.iter().position(|b| cpu(b) == want) {
            return Some((ci, oi));
        }
    }
    None
}

fn arena_attempts(card: u64, own: u64, local_room: Option<u64>) -> u64 {
    if card == 0 {
        return 0;
    }
    let existing = 64.min(TRIED / (card + own));
    local_room.map_or(existing, |room| existing.min(room.saturating_sub(own).saturating_sub(ARENA_RESERVE) / card))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ArenaHeap {
    Upload,
    Ordinary,
    Copy,
}

#[derive(Debug)]
struct HeapError {
    message: String,
    code: Option<HRESULT>,
}

impl HeapError {
    fn other(message: impl Into<String>) -> Self {
        Self { message: message.into(), code: None }
    }

    fn at(what: &'static str) -> impl FnOnce(windows::core::Error) -> Self {
        move |e| Self { code: Some(e.code()), message: err(what)(e) }
    }

    fn memory_code(code: HRESULT) -> bool {
        [E_OUTOFMEMORY, ERROR_NOT_ENOUGH_MEMORY.to_hresult(), ERROR_COMMITMENT_LIMIT.to_hresult()].contains(&code)
    }

    fn pressure(&self) -> bool {
        self.code.is_some_and(Self::memory_code)
    }
}

/// Holds candidate heaps during [`Space::in_a_row`] / [`Space::in_a_row_virtual`] so unmatched heaps
/// always release their `counts.heaps` accounting even on an allocation error.
struct TriedHeaps<'a, H = Heap> {
    cards: Vec<H>,
    owns: Vec<H>,
    card: u64,
    own: u64,
    total: &'a AtomicU64,
}

impl<H> Drop for TriedHeaps<'_, H> {
    fn drop(&mut self) {
        let bytes = self.cards.len() as u64 * self.card + self.owns.len() as u64 * self.own;
        self.cards.clear();
        self.owns.clear();
        if bytes != 0 {
            self.total.fetch_sub(bytes, Relaxed);
        }
    }
}

impl Space {
    pub(crate) fn new(device: &ID3D12Device) -> Result<Space, String> {
        let second = second();
        Ok(Space {
            second_from: second.as_ref().map_or(0, |s| s.from),
            device: device.clone(),
            parts: (0..SPAN / STEP).map(|_| OnceLock::new()).collect(),
            shown: (0..SHOWS).map(|_| OnceLock::new()).collect(),
            backing: Mutex::new(Backing {
                second,
                heaps: Vec::new(),
                vacant: BTreeSet::new(),
                empty: VecDeque::new(),
                gone: VecDeque::new(),
                first: 0,
                shown: Map::default(),
                free: FreeTiles::new(),
                places: Map::default(),
                held: Map::default(),
                meant: Map::default(),
                leaving: VecDeque::new(),
                left: Map::default(),
            }),
            mapper: Mapper::new(device)?,
            worker: AtomicBool::new(false),
            retiring: AtomicBool::new(false),
            called: Condvar::new(),
            frame: AtomicU64::new(0),
            arena: OnceLock::new(),
            counts: Counts::default(),
        })
    }

    /// Who puts the memory there: queues that run lists wait for it ([`Mapper::wanted`]).
    pub(crate) fn mapper(&self) -> &Arc<Mapper> {
        &self.mapper
    }

    #[inline]
    fn part(&self, step: u64) -> Option<&Part> {
        self.parts.get(step as usize)?.get().map(|p| &**p)
    }

    /// The same, made if nothing of it was used yet. (`step` lies in the span.)
    fn part_of(&self, step: u64) -> &Part {
        self.parts[step as usize].get_or_init(|| {
            Box::new(Part {
                window: OnceLock::new(),
                earlier: Default::default(),
                in_earlier: (0..PER).map(|_| AtomicU8::new(0)).collect(),
                granules: (0..PER).map(|_| AtomicUsize::new(0)).collect(),
                also_before: (0..PER).map(|_| AtomicBool::new(false)).collect(),
                slots: (0..PER).map(|_| GranuleSlots::default()).collect(),
                written: (0..PER).map(|_| AtomicU32::new(0)).collect(),
            })
        })
    }

    /// Where the processor finds a granule's memory (0: it has none).
    #[inline]
    fn granule(&self, g: u64) -> usize {
        self.part(g / PER).map_or(0, |p| p.granules[(g % PER) as usize].load(Acquire))
    }

    fn set_granule(&self, g: u64, cpu: usize) {
        let p = self.part_of(g / PER);
        p.granules[(g % PER) as usize].store(cpu, Release);
        p.written[(g % PER) as usize].fetch_add(1, Release);
    }

    /// A number that changes when somebody has written one of the 64 KiB these bytes lie in ([`Self::write`]). `None`: nobody would see it (the
    /// title's own memory shown in place, the block of the frames' data), or there is no memory.
    pub(crate) fn stamp(&self, address: u64, len: u64) -> Option<u64> {
        if len == 0 || !Self::holds(address, len) || self.shown(address).is_some() || self.in_arena(address) {
            return None;
        }
        let mut all = 0;
        for g in address / GRANULE..=(address + len - 1) / GRANULE {
            let (p, i) = (self.part(g / PER)?, (g % PER) as usize);
            if p.granules[i].load(Acquire) == 0 {
                return None;
            }
            all += u64::from(p.written[i].load(Acquire));
        }
        Some(all)
    }

    fn also_before(&self, g: u64) -> bool {
        self.part(g / PER).is_some_and(|p| p.also_before[(g % PER) as usize].load(Acquire))
    }

    fn set_also_before(&self, g: u64, it: bool) {
        self.part_of(g / PER).also_before[(g % PER) as usize].store(it, Release);
    }

    /// The block of the title's own memory that stands for an address.
    #[inline]
    fn shown(&self, address: u64) -> Option<&Shown> {
        match self.shown_at(address / GRANULE) & BLOCK {
            0 => None,
            n => self.shown[usize::from(n) - 1].get(),
        }
    }

    /// See [`GranuleSlots::shown`].
    #[inline]
    fn shown_at(&self, g: u64) -> u16 {
        self.part(g / PER).map_or(0, |p| p.slots[(g % PER) as usize].shown.load(Acquire))
    }

    /// The title's own memory is shown at an address, and no buffer that both use lies there: a buffer of the card's may, soon, and then it is other
    /// memory at another address of the card's.
    #[inline]
    pub(crate) fn may_go(&self, address: u64) -> bool {
        address < SPAN && self.shown_at(address / GRANULE) & (LOOSE | NAMED) != 0
    }

    /// The window an address lies in, if there is one yet.
    #[inline]
    fn window_at(&self, address: u64) -> Option<&Window> {
        self.part(address / STEP)?.window.get()
    }

    /// The buffer an address lies in and the place in it (below [`STEP`]). `None` where nothing was ever put.
    #[inline]
    pub(crate) fn place(&self, address: u64) -> Option<(&ID3D12Resource, u64)> {
        if let Some(s) = self.shown(address) {
            return Some((&s.resource, address - s.from));
        }
        Some((&self.window_at(address)?.resource, address % STEP))
    }

    /// A texture can reuse the title's bytes before the previous buffer's last lists finish.
    /// Those lists still use the card's tile. Only copy to an already open, writable block
    /// of the title's own memory. Never redirect the window or shorten the tile's lifetime.
    pub(super) fn retiring_rows(&self, address: u64, bytes: u64) -> Option<(&ID3D12Resource, u64)> {
        if bytes == 0 || bytes > STEP || !Self::holds(address, bytes) {
            return None;
        }
        let blocks = {
            let b = self.lock();
            let mut retiring = false;
            for (g, _) in Self::touched(address, bytes) {
                if b.held.contains_key(&g) {
                    return None;
                }
                if b.places.contains_key(&g) {
                    if !b.left.contains_key(&g) {
                        return None;
                    }
                    retiring = true;
                }
            }
            if !retiring {
                return None;
            }
            self.counts.shows.load(Relaxed) as usize
        };
        // These blocks stay for the life of the space. Do not open memory by address here.
        let s = self.shown[..blocks].iter().filter_map(OnceLock::get).find(|s| s.from <= address && address + bytes <= s.to)?;
        let at = address - s.from;
        (s.first && s.flags.contains(D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS) && at + bytes <= 1 << 32).then_some((&s.resource, at))
    }

    /// How many bytes from an address on lie in the buffer [`Self::place`] says.
    pub(crate) fn room(&self, address: u64) -> u64 {
        self.shown(address).map_or(2 * STEP - address % STEP, |s| s.to - address)
    }

    /// How many of `len` bytes from an address on have the same kind of memory, and lie in that buffer.
    pub(crate) fn run(&self, address: u64, len: u64) -> u64 {
        let of = |g| self.shown_at(g) & BLOCK;
        let (first, last) = (address / GRANULE, (address + len.max(1) - 1) / GRANULE);
        let end = (first + 1..=last).find(|&g| of(g) != of(first)).map_or(address + len, |g| g * GRANULE);
        (end - address).min(self.room(address))
    }

    /// The card's address of a title address (0 where nothing was ever put).
    #[inline]
    pub(crate) fn va(&self, address: u64) -> u64 {
        if let Some(s) = self.shown(address) {
            return s.va + (address - s.from);
        }
        self.window_at(address).map_or(0, |w| w.va + address % STEP)
    }

    /// What lies at one of the card's addresses, for the report of a card that stopped.
    pub(crate) fn what_is(&self, va: u64) -> Option<String> {
        if let Some(s) = self.shown.iter().filter_map(OnceLock::get).find(|s| va.wrapping_sub(s.va) < s.to - s.from) {
            return Some(format!("the title's own memory at {:#x}, shown in place ({:#x} to {:#x})", s.from + (va - s.va), s.from, s.to));
        }
        for (step, p) in self.parts.iter().enumerate().filter_map(|(step, p)| Some((step as u64, p.get()?))) {
            for (earlier, w) in [&p.window, &p.earlier[0], &p.earlier[1]].into_iter().enumerate().filter_map(|(i, w)| Some((i as u64, w.get()?))) {
                if va.wrapping_sub(w.va) >= 2 * STEP {
                    continue;
                }
                let address = (step * STEP + (va - w.va)).wrapping_sub(earlier * GRANULE);
                let g = address / GRANULE;
                // (Nobody waits for a lock when everything has stopped.)
                let books = self.backing.try_lock().ok();
                let held = books.as_ref().map_or("?".into(), |b| b.held.get(&g).copied().unwrap_or(0).to_string());
                let shows = books.as_ref().is_some_and(|b| b.shown.contains_key(&Place::new(step as u32, earlier as u8, ((va - w.va) / GRANULE) as u32)));
                return Some(format!(
                    "the title's {address:#x} in the window of {:#x} that begins {earlier} granules early: {}, held by {held}, {} there{}",
                    step * STEP,
                    if self.granule(g) == 0 { "no memory of its own" } else { "memory behind it" },
                    if shows { "a tile is shown" } else { "nothing is shown" },
                    if self.in_arena(address) { ", the frames' data" } else { "" },
                ));
            }
        }
        None
    }

    /// The same for an address nothing was put at yet: a view may name it (what has no memory reads as nothing).
    pub(crate) fn place_of_any(&self, address: u64) -> Option<(&ID3D12Resource, u64)> {
        self.resolve_any(address).map(|(r, at, _, _)| (r, at))
    }

    /// Resolve a buffer resource, offset within it, remaining room, and GPU VA in one lookup,
    /// creating the step window on demand if nothing was put there yet.
    #[inline]
    pub(crate) fn resolve_any(&self, address: u64) -> Option<(&ID3D12Resource, u64, u64, u64)> {
        if address >= SPAN {
            return None;
        }
        let step = address / STEP;
        if let Some(part) = self.part(step) {
            let block = self.shown_at(address / GRANULE) & BLOCK;
            if block != 0 {
                let s = self.shown[usize::from(block) - 1].get()?;
                let at = address - s.from;
                return Some((&s.resource, at, s.to - address, s.va + at));
            }
            if let Some(w) = part.window.get() {
                let at = address % STEP;
                return Some((&w.resource, at, 2 * STEP - at, w.va + at));
            }
        }
        let w = {
            let _one = self.lock();
            if let Some(s) = self.shown(address) {
                let at = address - s.from;
                return Some((&s.resource, at, s.to - address, s.va + at));
            }
            self.window(step).ok()?
        };
        let at = address % STEP;
        Some((&w.resource, at, 2 * STEP - at, w.va + at))
    }

    /// The title address of one the processor used: the engine writes its arena where the card's memory is mapped, and hands such a
    /// pointer on as the address in places.
    #[inline]
    pub(crate) fn title_address(&self, a: u64) -> u64 {
        match self.arena.get() {
            Some(b) if a.wrapping_sub(b.cpu) < b.len => b.address + (a - b.cpu),
            _ => a,
        }
    }

    /// The engine is done with a stretch of memory the processor reads too: the card is to see it ([`Cached::written_back`]). `false`: it is
    /// memory of another kind, where the card sees everything as soon as it is written.
    ///
    /// # Safety
    /// See there.
    pub(crate) unsafe fn written_back(&self, at: usize, bytes: usize) -> bool {
        // SAFETY: the caller's.
        self.arena.get().and_then(|b| b.cached.as_ref()).is_some_and(|c| unsafe { c.written_back(at, bytes) })
    }

    /// The same for a large stretch in which others may be at work ([`Cached::written_back_whole`]).
    ///
    /// # Safety
    /// See there.
    pub(crate) unsafe fn written_back_whole(&self, at: usize, bytes: usize) {
        if let Some(c) = self.cached() {
            // SAFETY: the caller's.
            unsafe { c.written_back_whole(at, bytes) };
        }
    }

    /// Bytes at a title address in the block of [`Self::arena`] were written in place, and are done with.
    pub(crate) fn in_place(&self, address: u64, len: u64) {
        if self.in_arena(address)
            && let Some(at) = self.pointer(address)
        {
            // SAFETY: in the block, which is one piece for the processor.
            unsafe { self.written_back(at as usize, len as usize) };
        }
    }

    /// The part of the frames' data the processor reads too.
    pub(crate) fn cached(&self) -> Option<&Cached> {
        self.arena.get()?.cached.as_ref()
    }

    /// The bytes at a title address are in the block of [`Self::arena`].
    #[inline]
    pub(crate) fn in_arena(&self, address: u64) -> bool {
        self.arena.get().is_some_and(|b| address.wrapping_sub(b.address) < b.len)
    }

    fn lock(&self) -> MutexGuard<'_, Backing> {
        self.backing.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The window of a step, made at its first use (under the backing's lock).
    fn window(&self, at: u64) -> Result<&Window, String> {
        self.window_from(at, 0)
    }

    /// The same, or the one that begins one or two granules before the step does.
    fn window_from(&self, at: u64, earlier: u32) -> Result<&Window, String> {
        if at >= SPAN / STEP {
            return Err("past the span".into());
        }
        let part = self.part_of(at);
        let cell = if earlier == 0 { &part.window } else { &part.earlier[earlier as usize - 1] };
        if let Some(w) = cell.get() {
            return Ok(w);
        }
        let desc = buffer_desc(2 * STEP, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: a plain creation.
        unsafe { self.device.CreateReservedResource(&desc, D3D12_RESOURCE_STATE_COMMON, None, &mut resource) }.map_err(err("a window"))?;
        let resource = resource.ok_or("no window")?;
        // SAFETY: a name for reports; the text is copied.
        let _ = unsafe { resource.SetName(&HSTRING::from(format!("window {:#x} -{earlier}", at * STEP))) };
        // SAFETY: a plain query.
        let va = unsafe { resource.GetGPUVirtualAddress() };
        Ok(cell.get_or_init(|| Window { resource, va }))
    }

    /// Where else a granule is shown: the windows that begin earlier (the step, how many granules), and its place in them.
    fn seen_earlier(&self, g: u64) -> impl Iterator<Item = (u64, u32, u32)> + use<> {
        let bits = self.part(g / PER).map_or(0, |p| p.in_earlier[(g % PER) as usize].load(Acquire));
        (0..4u32).filter(move |b| bits >> b & 1 != 0).map(move |b| {
            let (step, earlier) = (g / PER - u64::from(b / 2), b % 2 + 1);
            (step, earlier, (g - step * PER) as u32 + earlier)
        })
    }

    /// A place for a view of 12-byte texels that begins at an address: a buffer, the place in it, a multiple of 12, and how many bytes lie
    /// there from it on. The `len` bytes are shown there from now on, with whatever memory they have or get. `None`: the address is no
    /// multiple of 4, it lies outside, or in the first granules of a block of the title's own memory, which has nothing in front.
    pub(crate) fn on_twelve(&self, address: u64, len: u64) -> Option<(&ID3D12Resource, u64, u64)> {
        let (buffer, at) = self.place_of_any(address)?;
        let (off, room) = ((at % 12) as u32, self.room(address));
        if off == 0 {
            return Some((buffer, at, room));
        }
        if off % 4 != 0 {
            return None;
        }
        if let Some(s) = self.shown(address) {
            let later = off / 4;
            let from = u64::from(later) * GRANULE;
            if at < from {
                return None;
            }
            let cell = &s.later[later as usize - 1];
            if cell.get().is_none() {
                let made = self.over(&s.heap, from, s.to - s.from - from, s.flags).ok()?;
                let _ = cell.set(made);
            }
            return Some((cell.get()?, at - from, room));
        }
        let earlier = 3 - off / 4;
        let (step, more) = (address / STEP, u64::from(earlier) * GRANULE);
        // (The last granules of the window's second half have moved out of it.)
        let last = ((address + len.max(1) - 1) / GRANULE).min((step + 2) * PER - 1 - u64::from(earlier));
        let bit = |g: u64| 1u8 << (earlier - 1 + 2 * (g / PER - step) as u32);
        let fresh = |g: &u64| self.part(g / PER).is_none_or(|p| p.in_earlier[(g % PER) as usize].load(Acquire) & bit(*g) == 0);
        if (address / GRANULE..=last).any(|g| fresh(&g)) {
            let mut b = self.lock();
            let all: Vec<u64> = (address / GRANULE..=last).filter(fresh).collect();
            let mut runs = Runs::default();
            for g in &all {
                if let Some(&tile) = b.places.get(g) {
                    runs.add(step, earlier, (g - step * PER) as u32 + earlier, tile);
                }
            }
            self.window_from(step, earlier).ok()?;
            self.map(&mut b, runs.0).ok()?;
            for &g in &all {
                self.part_of(g / PER).in_earlier[(g % PER) as usize].fetch_or(bit(g), Release);
            }
            self.counts.earlier.fetch_add(all.len() as u64, Relaxed);
        }
        Some((&self.part(step)?.earlier[earlier as usize - 1].get()?.resource, at + more, room - more))
    }

    /// Whether the bytes lie in the span, all of them.
    #[inline]
    pub(crate) fn holds(address: u64, len: u64) -> bool {
        address != 0 && address < SPAN && len <= SPAN - address
    }

    /// The granules some bytes touch, each with whether the window the bytes begin in holds it in its second half.
    fn touched(address: u64, len: u64) -> impl Iterator<Item = (u64, bool)> {
        let own = address / STEP;
        (address / GRANULE..=(address + len.max(1) - 1) / GRANULE).map(move |g| (g, g * GRANULE / STEP != own))
    }

    /// Whether memory stands behind all of the bytes, in the window they begin in too.
    pub(crate) fn backed(&self, address: u64, len: u64) -> bool {
        if !Self::holds(address, len) {
            return false;
        }
        if let Some(s) = self.shown(address) {
            return address + len <= s.to;
        }
        self.backed_in_window(address, len)
    }

    /// Whether memory stands behind `len` bytes at both addresses, and they lie in one buffer of the card's as far apart as the addresses say.
    /// (The frames' data is a buffer of its own, whatever lies beside it.)
    pub(crate) fn in_one_buffer(&self, a: u64, b: u64, len: u64) -> bool {
        if !self.backed(a, len) || !self.backed(b, len) || self.in_arena(a) != self.in_arena(b) {
            return false;
        }
        let (Some((of_a, at_a)), Some((of_b, at_b))) = (self.place(a), self.place(b)) else { return false };
        of_a.as_raw() == of_b.as_raw() && a.wrapping_sub(b) == at_a.wrapping_sub(at_b)
    }

    #[inline]
    fn backed_in_window(&self, address: u64, len: u64) -> bool {
        let first = address / GRANULE;
        let last = (address + len.max(1) - 1) / GRANULE;
        if first == last {
            return self.granule(first) != 0;
        }
        // A part stays in its OnceLock. Reuse it for the range, but read each granule afresh.
        if first / PER == last / PER {
            let Some(part) = self.part(first / PER) else { return false };
            let range = (first % PER) as usize..=(last % PER) as usize;
            return part.granules[range].iter().all(|g| g.load(Acquire) != 0);
        }
        // Over a seam, the first window must show the following granules too.
        Self::touched(address, len)
            .all(|(g, over)| self.granule(g) != 0 && (!over || self.also_before(g)))
    }

    /// Shows the title's own memory at these bytes to the card in place: from now on both see what the other writes there. Where memory of
    /// the card stands behind them already it stays (`Ok(false)`).
    pub(crate) fn show(&self, address: u64, len: u64, wants: Wants) -> Result<bool, String> {
        if !Self::holds(address, len) || len > STEP {
            self.counts.outside.fetch_add(1, Relaxed);
            return Err(format!("{address:#x} and {len} bytes behind it have no window"));
        }
        // (All of it is, and whoever needs it for good has said so.)
        let there = |(g, _)| self.shown_at(g) != 0 && (wants == Wants::Perhaps || self.shown_at(g) & LOOSE == 0);
        let end = address + len.max(1);
        let in_one = || self.shown(address).is_some_and(|s| address + len <= s.to);
        if wants != Wants::Buffer && in_one() && Self::touched(address, len).all(there) {
            return Ok(true);
        }
        let mut b = self.lock();
        if Self::touched(address, len).any(|(g, _)| b.places.contains_key(&g)) {
            return Ok(false);
        }
        if let Err(why) = self.show_locked(address, len, &wants) {
            self.counts.not_shown.fetch_add(1, Relaxed);
            return Err(why);
        }
        if wants != Wants::Perhaps {
            for (g, _) in Self::touched(address, len) {
                let meant = b.meant.entry(g).or_default();
                if let Wants::Always(who) = wants {
                    let begin = g * GRANULE;
                    let (from, to) = ((address.max(begin) - begin) as u32, (end.min(begin + GRANULE) - begin) as u32);
                    let named = meant.named.get_or_insert_with(|| Named { who, from, to, frame: self.frame.load(Relaxed) });
                    (named.from, named.to) = (named.from.min(from), named.to.max(to));
                } else {
                    meant.buffers += 1;
                }
                let bits = if meant.buffers == 0 { NAMED } else { 0 };
                self.needed(g, bits);
            }
        }
        if says()
            && let Wants::Always(who) = wants
        {
            tracing::info!("space: {who} names {len} bytes at {address:#x}, frame {}", self.frame.load(Relaxed));
        }
        Ok(true)
    }

    /// The buffer is gone that both used ([`Wants::Buffer`]).
    pub(crate) fn no_longer(&self, address: u64, len: u64) {
        let mut b = self.lock();
        for (g, _) in Self::touched(address, len) {
            let Some(meant) = b.meant.get_mut(&g) else { continue };
            meant.buffers = meant.buffers.saturating_sub(1);
            if meant.buffers == 0 {
                let named = meant.named.is_some();
                if !named {
                    b.meant.remove(&g);
                }
                self.needed(g, if named { NAMED } else { LOOSE });
            }
        }
    }

    /// Writes down who needs a granule of the title's memory that is shown: [`LOOSE`], [`NAMED`], or nought for buffers that both use.
    fn needed(&self, g: u64, bits: u16) {
        // (Under the lock, as all that changes it.)
        let at = &self.part_of(g / PER).slots[(g % PER) as usize].shown;
        at.store(at.load(Relaxed) & BLOCK | bits, Release);
    }

    #[cfg(test)]
    pub(crate) fn opened_by_address(&self) -> u64 {
        self.counts.by_address.load(Relaxed)
    }

    /// The card sees the title's own memory at an address.
    #[cfg(test)]
    pub(crate) fn is_shown(&self, address: u64) -> bool {
        address < SPAN && self.shown(address).is_some()
    }

    /// `asks`: who, for the log.
    fn show_locked(&self, address: u64, len: u64, asks: &dyn std::fmt::Debug) -> Result<(), String> {
        let end = address + len.max(1);
        let blocks = self.counts.shows.load(Relaxed) as usize;
        // (Opened already, while the card had memory of its own for these bytes.)
        let tag = || self.shown_at(address / GRANULE);
        let block = |n: usize| self.shown[n].get().map_or((0, 0, false), |s| (s.from, s.to, s.first));
        let (left, right) = match covering(address, end, blocks, tag, block) {
            Ok(n) => {
                self.lies_in(n, address, end);
                return Ok(());
            }
            Err(gap) => gap,
        };
        let cell = self.shown.get(blocks).ok_or("too many blocks of the title's memory")?;
        let mut made = self.open(address, end, asks)?;
        let (from, to) = (made.from, made.to);
        // An opened range can be much larger than the request. Check the whole range once, before publishing it.
        made.first = left <= from && to <= right;
        let _ = cell.set(made);
        self.counts.shows.fetch_add(1, Relaxed);
        self.counts.shown.fetch_add(to - from, Relaxed);
        self.lies_in(blocks, address, end);
        Ok(())
    }

    /// These bytes are those of block `n` of the title's memory from now on, but for the granules the card has memory of its own for. As far as
    /// this knows nobody needs those to be that were not yet.
    fn lies_in(&self, n: usize, from: u64, to: u64) {
        for g in from / GRANULE..to.div_ceil(GRANULE) {
            if self.granule(g) == 0 {
                let loose = match self.shown_at(g) {
                    0 => LOOSE,
                    before => before & !BLOCK,
                };
                self.part_of(g / PER).slots[(g % PER) as usize].shown.store((n as u16 + 1) | loose, Release);
            }
        }
    }

    /// Opens the title's memory with these bytes in it for the card.
    fn open(&self, address: u64, end: u64, asks: &dyn std::fmt::Debug) -> Result<Shown, String> {
        let device: ID3D12Device13 = self.device.cast().map_err(err("a device that opens memory in place"))?;
        let (from, to, heap) = match pieces::around(address as usize) {
            Some(piece) if end > piece.to as u64 => return Err(format!("bytes in two pieces of the title's memory at {address:#x}, {} bytes", end - address)),
            Some(pieces::Piece { from, to, heap: Some(heap) }) => {
                // (It was opened when it was new, and let go until somebody wants to see it.)
                let its = heap.cast::<ID3D12Pageable>().map_err(err("a heap that comes and goes"))?;
                // SAFETY: a heap over memory that stays.
                unsafe { device.MakeResident(&[Some(its)]) }.map_err(err("memory of the title's in reach of the card"))?;
                (from as u64, to as u64, Ok(heap))
            }
            // Memory that came from somewhere else: no more of it than somebody asks for, because of what that does to it (see [`pieces`]).
            _ => {
                /// How many are told of; with `LARP_PC_RENDER_SPACE=1` all.
                const TOLD: u64 = 16;
                let (from, to) = Self::committed(address, end)?;
                if self.counts.by_address.fetch_add(1, Relaxed) < TOLD || says() {
                    tracing::warn!("space: {} bytes at {address:#x} are opened by their address, and stay with this program: {asks:?}", end - address);
                }
                // SAFETY: committed memory of the title's, whole granules of one allocation.
                (from, to, unsafe { device.OpenExistingHeapFromAddress1(from as *const _, (to - from) as usize) })
            }
        };
        let heap: ID3D12Heap = heap.map_err(err("opening memory in place"))?;
        // Memory the processor writes combined is for the card to read only.
        let both = D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS | D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER;
        let made = |flags| self.over(&heap, 0, to - from, flags).map(|r| (r, flags));
        let (resource, flags) = made(both).or_else(|_| made(D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER))?;
        // SAFETY: a plain query.
        let va = unsafe { resource.GetGPUVirtualAddress() };
        Ok(Shown { resource, va, from, to, later: Default::default(), heap, flags, first: false })
    }

    /// The whole granules some bytes lie in, if there is memory behind them that was asked for at one time.
    fn committed(address: u64, end: u64) -> Result<(u64, u64), String> {
        let (from, to) = (address / GRANULE * GRANULE, end.next_multiple_of(GRANULE));
        let (mut at, mut allocation) = (from, None);
        while at < to {
            let mut m = MEMORY_BASIC_INFORMATION::default();
            // SAFETY: a plain query into our own structure.
            let known = unsafe { VirtualQuery(Some(at as *const _), &mut m, size_of_val(&m)) } != 0;
            let good = known && m.State == MEM_COMMIT && m.Protect & (PAGE_NOACCESS | PAGE_GUARD) == PAGE_PROTECTION_FLAGS(0);
            if !good || *allocation.get_or_insert(m.AllocationBase) != m.AllocationBase {
                return Err(format!("no committed memory of the title's in one piece at {address:#x}, {} bytes ({from:#x} to {to:#x})", end - address));
            }
            at = m.BaseAddress as u64 + m.RegionSize as u64;
        }
        Ok((from, to))
    }

    /// A buffer over some of a heap that is the title's own memory. (`from` is a whole number of granules.)
    fn over(&self, heap: &ID3D12Heap, from: u64, bytes: u64, flags: D3D12_RESOURCE_FLAGS) -> Result<ID3D12Resource, String> {
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: a plain buffer inside the heap.
        unsafe { self.device.CreatePlacedResource(heap, from, &buffer_desc(bytes, flags), D3D12_RESOURCE_STATE_COMMON, None, &mut resource) }
            .map_err(err("a buffer over memory in place"))?;
        resource.ok_or("no buffer over memory in place".into())
    }

    /// Puts memory behind the bytes where none is yet. It returns when lists on any queue may use them.
    pub(crate) fn back(&self, address: u64, len: u64) -> Result<(), String> {
        if self.backed(address, len) {
            return Ok(());
        }
        self.back_locked(&mut self.lock(), address, len, false)
    }

    /// A buffer lies in the bytes from now on that only the card uses, and the processor where the engine says so: memory stands behind them until it
    /// is let go. `Ok(true)`: some of them were the title's own memory shown in place, and are the card's now, elsewhere: whatever names them by the
    /// card's address has to be told.
    pub(crate) fn hold(&self, address: u64, len: u64) -> Result<bool, String> {
        let mut b = self.lock();
        let shown = Self::holds(address, len) && len <= STEP && Self::touched(address, len).any(|(g, _)| self.shown_at(g) != 0);
        // Something else may lie in the same 64 KiB that needs the title's memory there, or was given it because of such a one. What was only named by
        // addresses in this buffer was this buffer, before the engine said so, or is gone: no two things lie at one address.
        let end = address + len.max(1);
        let others = |b: &Backing, g: u64| {
            let mine = |n: &Named| address <= g * GRANULE + u64::from(n.from) && g * GRANULE + u64::from(n.to) <= end;
            self.shown_at(g) != 0
                && (b.held.contains_key(&g) || b.meant.get(&g).is_some_and(|m| m.buffers != 0 || m.named.as_ref().is_some_and(|n| !mine(n))))
        };
        let with = Self::touched(address, len).map(|(g, _)| g).find(|&g| shown && others(&b, g));
        let needed = with.is_some();
        if let Some(g) = with {
            /// How many are told of; with `LARP_PC_RENDER_SPACE=1` all.
            const TOLD: u64 = 32;
            if says() || self.counts.with_others.load(Relaxed) < TOLD {
                let held = b.held.get(&g).copied().unwrap_or(0);
                let (buffers, named) = b.meant.get(&g).map_or((0, None), |m| (m.buffers, m.named.as_ref()));
                let named = named.map(|n| format!(", {} named its bytes {}..{} in frame {}", n.who, n.from, n.to, n.frame)).unwrap_or_default();
                tracing::info!(
                    "space: {len} bytes of the card's at {address:#x} lie with others in the title's memory, frame {}: in the 64 KiB at {:#x} are {held} \
                     others of the card's and {buffers} buffers both use{named}",
                    self.frame.load(Relaxed),
                    g * GRANULE
                );
            }
            // Then all of it is that, as far as it goes: a buffer has one address on the card. (Where that cannot be, what is left gets the card's.)
            self.counts.with_others.fetch_add(1, Relaxed);
            if self.show_locked(address, len, &"what lies there with others").is_err() {
                self.counts.not_shown.fetch_add(1, Relaxed);
            }
        }
        if shown && !needed {
            for (g, _) in Self::touched(address, len) {
                b.meant.remove(&g);
            }
        }
        self.back_locked(&mut b, address, len, shown && !needed)?;
        for (g, _) in Self::touched(address, len) {
            *b.held.entry(g).or_default() += 1;
        }
        Ok(shown && !needed)
    }

    /// The buffer that lay there is gone.
    pub(crate) fn let_go(&self, address: u64, len: u64) {
        if !Self::holds(address, len) {
            return;
        }
        let mut b = self.lock();
        // Another holder can finish several frames later while we wait for the lock.
        let frame = self.frame.load(Relaxed);
        for (g, _) in Self::touched(address, len) {
            let Some(held) = b.held.get_mut(&g) else { continue };
            *held -= 1;
            if *held == 0 {
                b.held.remove(&g);
                b.leaving.push_back((frame, g));
                b.left.insert(g, frame);
            }
        }
    }

    /// How many frames there were.
    pub(crate) fn frames(&self) -> u64 {
        self.frame.load(Relaxed)
    }

    /// A frame ended: memory nobody has held for [`FRAMES`] of them is free for others.
    pub(crate) fn frame(&self) {
        let now = self.frame.fetch_add(1, Relaxed) + 1;
        let mut b = self.lock();
        while let Some(&(since, g)) = b.leaving.front()
            && since + FRAMES <= now
        {
            b.leaving.pop_front();
            // (Held again since, and left again: lists that are not over yet may read what lay there then. That is written down behind this one.)
            if b.left.get(&g) != Some(&since) {
                continue;
            }
            b.left.remove(&g);
            // (Held again since: it leaves another time.)
            if !b.held.contains_key(&g)
                && let Some(tile) = b.places.remove(&g)
            {
                let b = &mut *b;
                if b.free.give(&mut b.heaps, tile, now) {
                    let heap = &mut b.heaps[tile.0 as usize];
                    if heap.there().on_card {
                        card::idle(&self.device, &heap.there().heap);
                    }
                    let entry = heap.emptied(now, tile.0);
                    b.empty.push_back(entry);
                }
                // Its old place in the window still shows the tile until the address is used again: nothing reads there.
                self.set_granule(g, 0);
                self.set_also_before(g, false);
                if let Some(second) = &mut b.second {
                    if let Some(p) = self.part(g / PER) {
                        p.slots[(g % PER) as usize].second.store(0, Release);
                    }
                    let gone = second.forget(g);
                    self.counts.second.fetch_sub(gone, Relaxed);
                }
                self.counts.given_back.fetch_add(GRANULE, Relaxed);
            }
        }
        self.heaps_go(&mut b, now);
        if self.worker.load(Acquire) {
            let to_do = b.free.len() < LOW || b.gone.front().is_some_and(|(sent, _)| *sent <= self.mapper.done());
            drop(b);
            if to_do {
                self.called.notify_one();
            }
        } else {
            let gone = self.past(&mut b);
            drop(b);
            self.let_heaps_go(gone);
        }
    }

    /// Makes heaps ahead of need and gives those nothing leads to any more back to the card, until the process ends: a heap takes a millisecond
    /// or two either way, which nobody who loads or draws should wait. (Where nobody is in here it happens where it comes up.)
    pub(crate) fn work(&self) {
        self.worker.store(true, Release);
        loop {
            if let Err(why) = self.round(true) {
                // (Whoever needs one at once will say the same, and what went wrong for it.)
                tracing::warn!(why, "PC renderer: no memory of the card's ahead of need");
                std::thread::sleep(std::time::Duration::from_secs(5));
            }
        }
    }

    /// One round of that; `wait`: until there is something to do. Whether there was.
    fn round(&self, wait: bool) -> Result<bool, String> {
        let (gone, more) = {
            let mut b = self.lock();
            loop {
                let (gone, more) = (self.past(&mut b), b.free.len() < LOW);
                if more || !gone.is_empty() {
                    break (gone, more);
                }
                if !wait {
                    return Ok(false);
                }
                b = self.called.wait(b).unwrap_or_else(|e| e.into_inner());
            }
        };
        self.let_heaps_go(gone);
        if more {
            let heap = self.pieces()?;
            self.counts.ahead.fetch_add(1, Relaxed);
            self.deal(&mut self.lock(), heap);
        }
        Ok(true)
    }

    /// One completed unmap can miss the memory worker's last check before a pause.
    pub(super) fn retire_unmapped(&self, idle: impl FnOnce() -> bool) {
        if !self.retiring.load(Relaxed) || !self.worker.load(Acquire) {
            return;
        }
        let (first, ticket) = {
            let Ok(b) = self.backing.try_lock() else { return };
            let Some((ticket, heap)) = b.gone.front() else { return };
            if b.free.len() < LOW || *ticket == 0 || !heap.on_card || heap.twin.is_some() != self.mapper.twins.is_some() {
                return;
            }
            (b.first, *ticket)
        };
        if self.mapper.completed_unmaps().is_none_or(|done| done < ticket) || !idle() {
            return;
        }
        // SAFETY: the device belongs to this space.
        if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
            return;
        }
        let Ok(mut b) = self.backing.try_lock() else { return };
        // More than one heap can have the same ticket. Defer if the worker got there first.
        if b.first != first || b.free.len() < LOW {
            return;
        }
        let pair = if let Some(twins) = &self.mapper.twins {
            let Some((_, heap)) = b.gone.front_mut() else { return };
            if !heap.twin.as_ref().is_some_and(|m| Arc::ptr_eq(m, &self.mapper)) {
                return;
            }
            let Some(pair) = twins.take_idle(heap.cpu, heap.bytes as usize, &heap._whole) else { return };
            // The registration is already gone. Heap::drop must not unregister a later use of the address.
            heap.twin = None;
            Some(pair)
        } else {
            None
        };
        let Some((_, heap)) = b.gone.pop_front() else { return };
        b.first = b.first.wrapping_add(1);
        self.retiring.store(!b.gone.is_empty(), Relaxed);
        drop(b);
        self.counts.heaps.fetch_sub(HEAP, Relaxed);
        self.counts.heaps_gone.fetch_add(1, Relaxed);
        drop(pair);
        drop(heap);
    }

    /// Heaps nothing leads to any more, out of the books.
    fn past(&self, b: &mut Backing) -> Vec<Heap> {
        if b.gone.is_empty() {
            return Vec::new();
        }
        let done = self.mapper.done();
        let count = b.gone.iter().take_while(|(sent, _)| *sent <= done).count();
        if count != 0 {
            b.first = b.first.wrapping_add(count as u64);
            self.retiring.store(count != b.gone.len(), Relaxed);
        }
        b.gone.drain(..count).map(|(_, h)| h).collect()
    }

    fn let_heaps_go(&self, gone: Vec<Heap>) {
        self.counts.heaps.fetch_sub(HEAP * gone.len() as u64, Relaxed);
        self.counts.heaps_gone.fetch_add(gone.len() as u64, Relaxed);
    }

    /// The granules of a heap are there for whoever needs some.
    fn deal(&self, b: &mut Backing, heap: Heap) {
        if heap.on_card {
            card::idle(&self.device, &heap.heap);
        }
        let n = b.vacant.pop_first().unwrap_or(b.heaps.len() as u32);
        match b.heaps.get_mut(n as usize) {
            Some(t) => *t = Tiles::dealt(heap),
            None => b.heaps.push(Tiles::dealt(heap)),
        }
        b.free.add_heap(n);
    }

    /// Heaps nothing was in for [`KEPT`] frames, or for too long by the clock ([`card::is_done_with`]), go back to the card, but for [`SPARE`].
    fn heaps_go(&self, b: &mut Backing, now: u64) {
        let (mut going, mut spared) = (Vec::new(), Vec::new());
        let idle = |t: &Tiles| t.used == 0 && t.heap.is_some() && !t.shows.is_empty();
        // Under the backing lock only the heaps retired below can change this count.
        let mut remaining = None;
        while let Some(&(since, n, at)) = b.empty.front()
            && (since + KEPT <= now || card::is_done_with(at))
        {
            b.empty.pop_front();
            let tiles = &mut b.heaps[n as usize];
            tiles.queued -= 1;
            // Only the last return can retire a heap that ran empty more than once.
            if tiles.queued != 0 || !idle(tiles) {
                continue;
            }
            let left = remaining.get_or_insert_with(|| b.heaps.iter().filter(|t| idle(t)).count());
            if *left <= spare() {
                spared.push(b.heaps[n as usize].emptied(now, n));
            } else if let Some(heap) = self.nothing_leads_to(b, n) {
                going.push(heap);
                *left -= 1;
            }
        }
        b.empty.extend(spared);
        if !going.is_empty() {
            let after = self.mapper.sent();
            b.gone.extend(going.into_iter().map(|h| (after, h)));
            self.retiring.store(true, Relaxed);
        }
    }

    /// Takes a heap with nothing in it out of the books. Every place that still shows some of it shows nothing from now on: it reads as noughts.
    fn nothing_leads_to(&self, b: &mut Backing, n: u32) -> Option<Heap> {
        let tiles = &mut b.heaps[n as usize];
        let heap = tiles.heap.take()?;
        let shows_by_tile = std::mem::take(&mut tiles.shows);
        b.free.remove_heap(n, tiles);
        let mut places: Vec<Place> = Vec::new();
        for (t, shows) in shows_by_tile.into_iter().enumerate() {
            places.extend(shows.into_iter().filter(|p| b.shown.get(p) == Some(&(n, t as u32)) && b.shown.remove(p).is_some()));
        }
        b.vacant.insert(n);
        places.sort_unstable();
        for of_window in places.chunk_by(|a, b| a.window() == b.window()) {
            let (step, earlier) = of_window[0].window();
            let Ok(window) = self.window_from(step.into(), earlier.into()) else { continue };
            let rows: Vec<Row> = of_window.chunk_by(|a, b| a.granule() + 1 == b.granule()).map(|r| Row { to: r[0].granule(), from: 0, tiles: r.len() as u32 }).collect();
            self.mapper.map(&window.resource, None, &rows);
        }
        Some(heap)
    }

    /// (Under the backing's lock. `instead`: also behind what is shown in place, which it is no longer then.)
    fn back_locked(&self, b: &mut Backing, address: u64, len: u64, instead: bool) -> Result<(), String> {
        if !Self::holds(address, len) || len > STEP {
            self.counts.outside.fetch_add(1, Relaxed);
            return Err(format!("{address:#x} and {len} bytes behind it have no window"));
        }
        if !instead && self.backed(address, len) {
            return Ok(());
        }
        let began = std::time::Instant::now();
        let (mut fresh, mut over_seam): (Vec<u64>, Vec<u64>) = (Vec::new(), Vec::new());
        let mut runs = Runs::default();
        for (g, over) in Self::touched(address, len) {
            // (Shown in place: that is its memory.)
            if !instead && self.shown_at(g) != 0 {
                continue;
            }
            if self.granule(g) == 0 {
                // (A mapping that failed half way left a place without a window: it is used now.)
                let tile = match b.places.get(&g).copied() {
                    Some(tile) => tile,
                    None => {
                        if b.free.is_empty() {
                            let hurry = std::time::Instant::now();
                            self.deal(b, self.pieces()?);
                            self.counts.at_once.fetch_add(1, Relaxed);
                            slow::spent(On::Heaps, hurry.elapsed());
                        }
                        // Pack the fullest active heap first so sparse and retiring heaps drain cleanly.
                        let tile = b.free.take(&mut b.heaps).ok_or("no tile")?;
                        let h = &b.heaps[tile.0 as usize];
                        if h.used == 1 && h.there().on_card {
                            card::stays(&self.device, &h.there().heap, false);
                        }
                        b.places.insert(g, tile);
                        tile
                    }
                };
                runs.add(g / PER, 0, (g % PER) as u32, tile);
                if let Some(second) = &b.second {
                    for alias in second.at.get(&g).into_iter().flatten() {
                        runs.add(second.from / STEP, 0, (second.from % STEP / GRANULE) as u32 + u32::from(alias.slot), tile);
                    }
                }
                for (step, earlier, to) in self.seen_earlier(g) {
                    runs.add(step, earlier, to, tile);
                }
                fresh.push(g);
            }
            if over && !self.also_before(g) {
                let before = address / STEP;
                runs.add(before, 0, (g - before * PER) as u32, b.places[&g]);
                over_seam.push(g);
            }
        }
        self.map(b, runs.0)?;
        if b.free.len() < LOW && self.worker.load(Acquire) {
            self.called.notify_one();
        }
        self.counts.backed.fetch_add(fresh.len() as u64 * GRANULE, Relaxed);
        self.counts.over_seams.fetch_add(over_seam.len() as u64, Relaxed);
        for g in fresh {
            let (heap, tile) = b.places[&g];
            let cpu = b.heaps[heap as usize].there().cpu + tile as usize * GRANULE as usize;
            if instead && self.shown_at(g) != 0 {
                // (What else lies there and was never announced is there still. If some of it cannot be read, nobody ever wrote it.)
                // SAFETY: memory of ours that nobody else has yet.
                let copied = files::copied(g * GRANULE, unsafe { std::slice::from_raw_parts_mut(cpu as *mut u8, GRANULE as usize) });
                self.wrote(g * GRANULE, cpu, GRANULE);
                if copied && self.mapper.twins.is_none() {
                    self.counts.copied.fetch_add(GRANULE, Relaxed);
                }
                self.counts.instead.fetch_add(1, Relaxed);
            }
            self.set_granule(g, cpu);
            self.part_of(g / PER).slots[(g % PER) as usize].shown.store(0, Release);
        }
        for g in over_seam {
            self.set_also_before(g, true);
        }
        self.counts.mapping_us.fetch_add(began.elapsed().as_micros() as u64, Relaxed);
        slow::spent(On::Mapping, began.elapsed());
        Ok(())
    }

    /// Shows the runs' tiles in their windows. Queues that run lists wait for it ([`Mapper::before`]); nobody does here.
    fn map(&self, b: &mut Backing, mut runs: Vec<Run>) -> Result<(), String> {
        if runs.is_empty() {
            return Ok(());
        }
        // (A call takes as many as there are of one window and one heap, and costs as much as for one.)
        let of = |r: &Run| (r.window, r.earlier, r.heap);
        runs.sort_by_key(of);
        for some in runs.chunk_by(|a, b| of(a) == of(b)) {
            let w = self.window_from(some[0].window, some[0].earlier)?;
            let rows: Vec<Row> = some.iter().map(|r| Row { to: r.to, from: r.from, tiles: r.tiles }).collect();
            self.mapper.map(&w.resource, Some(&b.heaps[some[0].heap as usize].there().heap), &rows);
        }
        for r in &runs {
            for i in 0..r.tiles {
                let (place, tile) = (Place::new(r.window as u32, r.earlier as u8, r.to + i), (r.heap, r.from + i));
                b.shown.insert(place, tile);
                if let Some(shows) = b.heaps[r.heap as usize].shows.get_mut(tile.1 as usize) {
                    if shows.len() > 4 {
                        shows.retain(|p| *p != place && b.shown.get(p) == Some(&tile));
                    }
                    shows.push(place);
                }
            }
        }
        self.counts.mappings.fetch_add(runs.len() as u64, Relaxed);
        Ok(())
    }

    /// Memory of its own behind the block of the engine's frames, for good; it returns where the processor finds it, in one piece. (Once.) The
    /// first `named` bytes are the arena's pages, with constants in them. What lies before `read` the processor only writes: that is memory
    /// of the card. The rest it reads too (lists of things placed in the world, for one, some thousands a frame): that is ordinary memory for
    /// the processor and other memory for the card, which gets there what the engine is done with ([`Self::written_back`]).
    pub(crate) fn arena(&self, address: u64, len: u64, named: u64, read: u64) -> Result<usize, String> {
        let local_room = self.mapper.twins.is_none().then(card::memory_used).flatten().map(|[used, budget]| budget.saturating_sub(used));
        self.arena_with_heaps(address, len, named, read, local_room, |bytes, kind| self.arena_heap(bytes, kind))
    }

    fn arena_with_heaps(
        &self, address: u64, len: u64, named: u64, read: u64, local_room: Option<u64>, allocate: impl Fn(u64, ArenaHeap) -> Result<Heap, HeapError>,
    ) -> Result<usize, String> {
        if address % GRANULE != 0 || len == 0 || len > STEP || !Self::holds(address, len) {
            return Err(format!(
                "an arena of {len} bytes at {address:#x} does not fit an aligned window"
            ));
        }
        let tiles = len.div_ceil(GRANULE);
        let mut b = self.lock();
        let (from, to) = (address / GRANULE, address / GRANULE + tiles);
        if (from..to).any(|g| b.places.contains_key(&g)) || self.arena.get().is_some() {
            return Err("something lies in the arena already".into());
        }
        let window = from / PER;
        let window_start = window * PER;
        let seam = window_start + PER;
        if to > seam {
            self.window(window)?;
            self.window(window + 1)?;
        }
        // ReBAR can use VirtualAlloc for the ordinary tail at tile granularity. If we
        // cannot find space there, the paired search rounds the prefix down to ROUND.
        let rebar = self.mapper.twins.is_none();
        let exact_card = if read >= len { tiles } else { read / GRANULE };
        let exact_own = tiles - exact_card;
        let (virtual_pair, try_paired) = if rebar && exact_card != 0 && exact_own != 0 {
            let (card, own) = (exact_card * GRANULE, exact_own * GRANULE);
            match self.in_a_row_virtual(card, own, arena_attempts(card, own, local_room), &allocate) {
                Ok(pair) => (pair, true),
                Err(why) if why.pressure() => {
                    tracing::warn!("PC renderer: frame arena upload search is out of memory: {}", why.message);
                    (None, false)
                }
                Err(why) => return Err(why.message),
            }
        } else {
            (None, true)
        };
        let ((card, own, over), mut heaps, mut virtual_ordinary) = if let Some((heap, mem)) = virtual_pair {
            ((exact_card, exact_own, 0), vec![(exact_card * GRANULE, heap)], Some(mem))
        } else {
            let card = if read >= len { tiles } else { read / ROUND * (ROUND / GRANULE) };
            let own = tiles - card;
            let over = exact_card - card;
            let own_bytes = own * GRANULE;
            if let Some(room) = local_room
                && own_bytes > room
            {
                return Err(format!("the frame arena needs {own_bytes} bytes for its GPU copy, with {room} bytes left in the local budget"));
            }
            let attempts = if try_paired { arena_attempts(card * GRANULE, own_bytes, local_room) } else { 0 };
            let heaps = self.in_a_row(card * GRANULE, own_bytes, attempts, &allocate).map_err(|why| why.message)?;
            ((card, own, over), heaps, None)
        };
        let mut copy = (own != 0).then(|| allocate(own * GRANULE, ArenaHeap::Copy)).transpose();
        if rebar && heaps[0].1.on_card && copy.as_ref().is_err_and(HeapError::pressure) {
            // The driver can run out of local memory after the budget sample. Give back
            // the selected upload heap before retrying the copy with ordinary backing.
            self.discard_arena_heaps(heaps);
            drop(virtual_ordinary.take());
            let bytes = tiles * GRANULE;
            heaps = vec![(bytes, allocate(bytes, ArenaHeap::Ordinary).map_err(|why| why.message)?)];
            copy = allocate(own * GRANULE, ArenaHeap::Copy).map(Some);
        }
        let copy = match copy {
            Ok(copy) => copy,
            Err(why) => {
                self.discard_arena_heaps(heaps);
                return Err(why.message);
            }
        };
        let cpu = heaps[0].1.cpu;
        let on_card = if (heaps.len() == 2 || virtual_ordinary.is_some() || own == 0) && (!rebar || heaps[0].1.on_card) { card * GRANULE } else { 0 };
        let (at, bytes) = (cpu + (card * GRANULE) as usize, (own * GRANULE) as usize);
        // SAFETY: two mappings that stay (below), on 64 KiB each; new D3D12 heaps and `VirtualAlloc` memory are zeroed.
        let cached = copy.as_ref().map(|c| unsafe {
            match &self.mapper.twins {
                Some(twins) => {
                    let (_, ordinary) = heaps.last().expect("one at least");
                    twins.add(at, c._whole.clone(), ordinary._whole.clone(), at - ordinary.cpu, bytes);
                    Cached::of_twins(at, bytes, self.mapper.clone())
                }
                None => Cached::new(at, c.cpu, bytes),
            }
        });
        let first = b.heaps.len() as u32;
        // (One heap for all of it is ordinary memory, and what would be the card's lies in front.)
        let (ordinary, before) = if heaps.len() == 2 { (first + 1, 0) } else { (first, card) };
        b.heaps.extend(heaps.into_iter().map(|(_, h)| Tiles::whole(h)));
        let second = b.heaps.len() as u32;
        b.heaps.extend(copy.map(Tiles::whole));
        let mut runs = Vec::new();
        debug_assert!(virtual_ordinary.is_none() || over == 0);
        // (From which heap, for which tile on, from which of the heap's on, how many.)
        let parts = [(first, 0, 0, card), (ordinary, card, before, over), (second, card + over, over, own - over)];
        for (heap, tile, at, count) in parts.into_iter().filter(|(.., count)| *count != 0) {
            let first_tile = from + tile;
            runs.push(Run {
                window,
                earlier: 0,
                to: (first_tile - window_start) as u32,
                heap,
                from: at as u32,
                tiles: count as u32,
            });
            // A view starting before the seam uses the first window's second
            // half. A view starting after it uses the next window's first half.
            let next_start = first_tile.max(seam);
            let end = first_tile + count;
            if next_start < end {
                runs.push(Run {
                    window: window + 1,
                    earlier: 0,
                    to: (next_start - seam) as u32,
                    heap,
                    from: (at + next_start - first_tile) as u32,
                    tiles: (end - next_start) as u32,
                });
            }
            for t in 0..count {
                b.places.insert(from + tile + t, (heap, (at + t) as u32));
                runs.extend(self.seen_earlier(from + tile + t).map(|(window, earlier, to)| Run { window, earlier, to, heap, from: (at + t) as u32, tiles: 1 }));
            }
        }
        self.map(&mut b, runs)?;
        self.counts.over_seams.fetch_add(to.saturating_sub(seam), Relaxed);
        for g in seam..to {
            self.set_also_before(g, true);
        }
        for (tile, g) in (from..to).enumerate() {
            *b.held.entry(g).or_default() += 1;
            self.set_granule(g, cpu + tile * GRANULE as usize);
        }
        drop(b);
        let short = self.short(address, named).unwrap_or(0);
        let _ = self.arena.set(Arena { cpu: cpu as u64, address, len, named, short, on_card, cached, _ordinary: virtual_ordinary });
        Ok(cpu)
    }

    fn discard_arena_heaps(&self, heaps: Vec<(u64, Heap)>) {
        // These heaps have left TriedHeaps and have yet to enter Backing.
        let bytes = heaps.iter().map(|(_, heap)| heap.bytes).sum();
        drop(heaps);
        self.counts.heaps.fetch_sub(bytes, Relaxed);
    }

    /// Memory of ours the processor writes in place, with an address below [`SHORT`] too: what is written there the programs can name.
    pub(crate) fn near(&self, bytes: u64) -> Result<Mapped, String> {
        let count = bytes.div_ceil(GRANULE);
        // Reserve before making a heap: Kept can ask again on every miss when full.
        let (at, short) = {
            let mut b = self.lock();
            let second = b.second.as_mut().ok_or("no low addresses are to be had")?;
            self.window(second.from / STEP)?;
            let Some(at) = second.permanent(count) else {
                let mib = u64::from(second.granules) * GRANULE >> 20;
                return Err(format!("{mib} MiB of low addresses are too few"));
            };
            (at, second.from + u64::from(at) * GRANULE)
        };
        let h = self.heap_in(count * GRANULE, upload(&self.device), D3D12_HEAP_FLAG_NONE, &self.counts.bindings).inspect_err(|_| {
            if let Some(second) = &mut self.lock().second {
                second.free.give(at, count as u32);
            }
        }).map_err(|why| why.message)?;
        let (resource, cpu) = (h._whole.clone(), h.cpu);
        let mut b = self.lock();
        let n = b.heaps.len() as u32;
        b.heaps.push(Tiles::whole(h));
        self.map(&mut b, vec![Run { window: short / STEP, earlier: 0, to: (short % STEP / GRANULE) as u32, heap: n, from: 0, tiles: count as u32 }])?;
        // SAFETY: a plain question.
        Ok(Mapped { va: unsafe { resource.GetGPUVirtualAddress() }, cpu, resource, bytes: count * GRANULE, short })
    }

    /// Resolve a backed view without checking the same address again for each result.
    /// Return None exactly when backed() would require mapping.
    /// Return its GPU address and a short address (zero when unavailable).
    /// As in short(), an aligned high address may need a second mapping.
    #[inline]
    pub(super) fn known_bytes(&self, address: u64, len: u64) -> Option<(u64, u64)> {
        if !Self::holds(address, len) {
            return None;
        }
        let end = address + len;
        if let Some(s) = self.shown(address) {
            return (end <= s.to).then(|| (s.va + (address - s.from), 0));
        }
        if !self.backed_in_window(address, len) {
            return None;
        }
        let va = self.window_at(address).map_or(0, |w| w.va + address % STEP);
        let short = if address % 16 == 0 { self.window_short(address, len).unwrap_or(0) } else { 0 };
        Some((va, short))
    }

    /// An address below [`SHORT`] that means the same bytes: the address itself where it is one. `None`: they have none (the title's own
    /// memory shown in place has one address only, and the window over that shows nothing).
    pub(crate) fn short(&self, address: u64, len: u64) -> Option<u64> {
        if self.shown(address).is_some() {
            return None;
        }
        self.window_short(address, len)
    }

    /// A short address for a view already known to use a window.
    #[inline]
    fn window_short(&self, address: u64, len: u64) -> Option<u64> {
        if address + len <= SHORT {
            return Some(address);
        }
        if let Some(b) = self.arena.get() {
            let offset = address.wrapping_sub(b.address);
            if b.short != 0 && offset < b.named && len <= b.named - offset {
                return Some(b.short + offset);
            }
        }
        let found = self.second(address, len);
        if found.is_none() {
            self.counts.no_second.fetch_add(1, Relaxed);
        }
        found
    }

    fn second(&self, address: u64, len: u64) -> Option<u64> {
        if !Self::holds(address, len) || self.shown(address).is_some() {
            return None;
        }
        let first = address / GRANULE;
        let count = ((address + len.max(1) - 1) / GRANULE - first + 1) as u32;
        // Constants of a draw, nearly always: inside one granule that has its second address already.
        let alone = if count == 1 { self.part(first / PER).map(|p| &p.slots[(first % PER) as usize].second) } else { None };
        if let Some(n) = alone.map(|a| a.load(Acquire)).filter(|&n| n != 0) {
            return Some(self.second_from + u64::from(n - 1) * GRANULE + address % GRANULE);
        }
        let mut b = self.lock();
        let b = &mut *b;
        let second = b.second.as_mut()?;
        let (from, window) = (second.from, second.from / STEP);
        let place = |n: u32| Some(from + u64::from(n) * GRANULE + address % GRANULE);
        let known = |n: u32| {
            if let Some(a) = alone {
                a.store(Second::cached_slot(n), Release);
            }
        };
        if let Some(&n) = second.of.get(&(first, count)) {
            known(n);
            return place(n);
        }
        self.window(window).ok()?;
        let n = second.name(first, count)?;
        let mut runs = Vec::new();
        for (k, g) in (first..first + u64::from(count)).enumerate() {
            // (Without memory yet: it is shown here too as soon as it has some.)
            if let Some(&(heap, tile)) = b.places.get(&g) {
                runs.push(Run { window, earlier: 0, to: ((from % STEP) / GRANULE) as u32 + n + k as u32, heap, from: tile, tiles: 1 });
            }
        }
        self.counts.second.fetch_add(u64::from(count), Relaxed);
        if !runs.is_empty() {
            self.map(b, runs).ok()?;
        }
        known(n);
        place(n)
    }

    /// Allocates a `card`-byte upload heap and places `own` bytes of zero-initialized CPU-only
    /// ordinary memory immediately behind it at `a.cpu + card` via `VirtualAlloc`. Unmatched card
    /// heaps are held until return so cached WDDM slots are stepped past into free VA space.
    fn in_a_row_virtual(
        &self, card: u64, own: u64, attempts: u64, allocate: &impl Fn(u64, ArenaHeap) -> Result<Heap, HeapError>,
    ) -> Result<Option<(Heap, VirtualMem)>, HeapError> {
        let mut tried = TriedHeaps { cards: Vec::new(), owns: Vec::new(), card, own: 0, total: &self.counts.heaps };
        let card_usize = usize::try_from(card).map_err(|_| HeapError::other("arena card size overflows usize"))?;
        let own_usize = usize::try_from(own).map_err(|_| HeapError::other("arena ordinary size overflows usize"))?;
        for _ in 0..attempts {
            let a = allocate(card, ArenaHeap::Upload)?;
            // Hold the heap before the reservation so either error path rolls it back.
            let cpu = a.cpu;
            tried.cards.push(a);
            if let Some(next) = cpu.checked_add(card_usize) {
                // SAFETY: reserving and committing fresh zeroed ordinary memory at exact address `next`.
                let ptr = unsafe { VirtualAlloc(Some(next as *const _), own_usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
                if ptr.is_null() {
                    let error = windows::core::Error::from_thread();
                    if HeapError::memory_code(error.code()) {
                        return Err(HeapError::at("the arena's ordinary tail")(error));
                    }
                } else {
                    if ptr as usize == next {
                        // Fault physical pages once at startup so the first frames avoid minor page faults.
                        for off in (0..own_usize).step_by(4096) {
                            // SAFETY: `ptr` is freshly committed `PAGE_READWRITE` memory of `own_usize` bytes.
                            unsafe { ptr.cast::<u8>().add(off).write_volatile(0) };
                        }
                        return Ok(Some((tried.cards.pop().expect("the matching heap"), VirtualMem(ptr))));
                    }
                    // SAFETY: unexpected address; release immediately.
                    let _ = unsafe { VirtualFree(ptr, 0, MEM_RELEASE) };
                }
            }
        }
        Ok(None)
    }

    /// Memory of the card and ordinary memory behind it, in one piece for the processor. (Heaps made one after the other are mapped so unless
    /// something else is mapped in between.) Else ordinary memory for all of it: slower for the card, and right.
    fn in_a_row(
        &self, card: u64, own: u64, attempts: u64, allocate: &impl Fn(u64, ArenaHeap) -> Result<Heap, HeapError>,
    ) -> Result<Vec<(u64, Heap)>, HeapError> {
        let rebar = self.mapper.twins.is_none();
        let candidate = |bytes, kind| match allocate(bytes, kind) {
            Ok(heap) => Ok(Some(heap)),
            Err(why) if rebar && why.pressure() => {
                tracing::warn!("PC renderer: frame arena heap search is out of memory: {}", why.message);
                Ok(None)
            }
            Err(why) => Err(why),
        };
        if own == 0 {
            if (!rebar || attempts != 0) && let Some(heap) = candidate(card, ArenaHeap::Upload)? {
                return Ok(vec![(card, heap)]);
            }
        } else if card != 0 && attempts != 0 {
            // Keep unmatched heaps alive until the end so they fill VA holes, and match any
            // `(card, own)` pair across iterations (handling both bottom-up and top-down VA maps).
            let mut tried = TriedHeaps { cards: Vec::new(), owns: Vec::new(), card, own, total: &self.counts.heaps };
            let card_usize = card as usize;
            let mut found = None;
            for _ in 0..attempts {
                let Some(heap) = candidate(card, ArenaHeap::Upload)? else { break };
                tried.cards.push(heap);
                if let Some((ci, oi)) = find_contiguous_pair(&tried.cards, &tried.owns, card_usize, |h| h.cpu) {
                    let a = tried.cards.swap_remove(ci);
                    let b = tried.owns.swap_remove(oi);
                    found = Some(vec![(card, a), (own, b)]);
                    break;
                }
                let Some(heap) = candidate(own, ArenaHeap::Ordinary)? else { break };
                tried.owns.push(heap);
                if let Some((ci, oi)) = find_contiguous_pair(&tried.cards, &tried.owns, card_usize, |h| h.cpu) {
                    let a = tried.cards.swap_remove(ci);
                    let b = tried.owns.swap_remove(oi);
                    found = Some(vec![(card, a), (own, b)]);
                    break;
                }
            }
            drop(tried);
            if let Some(found) = found {
                return Ok(found);
            }
        }
        if card != 0 {
            tracing::warn!("PC renderer: the frame arena's {} KiB prefix stays in ordinary memory", card >> 10);
        }
        Ok(vec![(card + own, allocate(card + own, ArenaHeap::Ordinary)?)])
    }

    fn arena_heap(&self, bytes: u64, kind: ArenaHeap) -> Result<Heap, HeapError> {
        let properties = match kind {
            ArenaHeap::Copy if self.mapper.twins.is_some() => {
                return self.on_card(bytes, D3D12_HEAP_FLAG_NONE).map_err(HeapError::other);
            }
            ArenaHeap::Ordinary => D3D12_HEAP_PROPERTIES {
                Type: D3D12_HEAP_TYPE_CUSTOM,
                CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
                MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
                ..Default::default()
            },
            ArenaHeap::Upload | ArenaHeap::Copy => upload(&self.device),
        };
        self.heap_in(bytes, properties, D3D12_HEAP_FLAG_NONE, &self.counts.buffers)
    }

    /// A heap whose granules are dealt out: written in place, or on the card alone with a twin the processor writes.
    fn pieces(&self) -> Result<Heap, String> {
        let Some(twins) = &self.mapper.twins else {
            return self.heap_of(HEAP, upload(&self.device), D3D12_HEAP_FLAG_CREATE_NOT_ZEROED);
        };
        let ordinary = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let mut heap = self.on_card(HEAP, D3D12_HEAP_FLAG_CREATE_NOT_ZEROED)?;
        let mut own: Option<ID3D12Resource> = None;
        // SAFETY: a plain creation, mapped for good.
        unsafe {
            self.device
                .CreateCommittedResource(&ordinary, D3D12_HEAP_FLAG_NONE, &buffer_desc(HEAP, D3D12_RESOURCE_FLAG_NONE), D3D12_RESOURCE_STATE_COMMON, None, &mut own)
                .map_err(err("a heap's twin"))?;
            let own = own.ok_or("no twin")?;
            let mut cpu = std::ptr::null_mut();
            own.Map(0, None, Some(&mut cpu)).map_err(err("a twin's mapping"))?;
            heap.cpu = cpu as usize;
            twins.add(heap.cpu, heap._whole.clone(), own, 0, HEAP as usize);
        }
        heap.twin = Some(self.mapper.clone());
        Ok(heap)
    }

    /// A heap only the card sees: `cpu` is nought.
    fn on_card(&self, bytes: u64, flags: D3D12_HEAP_FLAGS) -> Result<Heap, String> {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: bytes,
            Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
            Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | flags,
        };
        let (mut heap, mut whole): (Option<ID3D12Heap>, Option<ID3D12Resource>) = (None, None);
        // SAFETY: plain creations.
        unsafe {
            self.device.CreateHeap(&desc, &mut heap).map_err(err("a heap"))?;
            let heap = heap.ok_or("no heap")?;
            card::priority(&self.device, &heap, D3D12_RESIDENCY_PRIORITY_HIGH);
            self.device
                .CreatePlacedResource(&heap, 0, &buffer_desc(bytes, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), D3D12_RESOURCE_STATE_COMMON, None, &mut whole)
                .map_err(err("a heap's buffer"))?;
            let whole = whole.ok_or("no buffer over the heap")?;
            let now = self.counts.heaps.fetch_add(bytes, Relaxed) + bytes;
            self.counts.heaps_most.fetch_max(now, Relaxed);
            Ok(Heap { heap, bytes, _whole: whole, cpu: 0, twin: None, on_card: true, _local: Some(self.counts.buffers.allocate(bytes)) })
        }
    }

    /// The processor wrote bytes of the granule at a title address, through [`Self::pointer`].
    fn wrote(&self, address: u64, to: usize, len: u64) {
        // (The frames' data is ordinary memory then, which the card reads itself.)
        if let Some(twins) = &self.mapper.twins
            && !self.in_arena(address)
        {
            twins.written(to, len as usize);
        }
    }

    fn heap(&self, bytes: u64) -> Result<Heap, String> {
        self.heap_of(bytes, upload(&self.device), D3D12_HEAP_FLAG_NONE)
    }

    fn heap_of(&self, bytes: u64, properties: D3D12_HEAP_PROPERTIES, flags: D3D12_HEAP_FLAGS) -> Result<Heap, String> {
        self.heap_in(bytes, properties, flags, &self.counts.buffers).map_err(|why| why.message)
    }

    fn heap_in(
        &self, bytes: u64, properties: D3D12_HEAP_PROPERTIES, flags: D3D12_HEAP_FLAGS, pool: &card::local::Counter,
    ) -> Result<Heap, HeapError> {
        let desc = D3D12_HEAP_DESC {
            SizeInBytes: bytes,
            Properties: properties,
            Alignment: D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64,
            Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | flags,
        };
        let (mut heap, mut whole): (Option<ID3D12Heap>, Option<ID3D12Resource>) = (None, None);
        // SAFETY: plain creations; the whole heap as one buffer gives the processor's address of it, mapped for good.
        unsafe {
            self.device.CreateHeap(&desc, &mut heap).map_err(HeapError::at("a heap"))?;
            let heap = heap.ok_or_else(|| HeapError::other("no heap"))?;
            let on_card = properties.MemoryPoolPreference != D3D12_MEMORY_POOL_L0;
            if on_card {
                card::stays(&self.device, &heap, false);
            }
            self.device
                .CreatePlacedResource(&heap, 0, &buffer_desc(bytes, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS), D3D12_RESOURCE_STATE_COMMON, None, &mut whole)
                .map_err(HeapError::at("a heap's buffer"))?;
            let whole = whole.ok_or_else(|| HeapError::other("no buffer over the heap"))?;
            let mut cpu = std::ptr::null_mut();
            whole.Map(0, None, Some(&mut cpu)).map_err(HeapError::at("a heap's mapping"))?;
            let now = self.counts.heaps.fetch_add(bytes, Relaxed) + bytes;
            self.counts.heaps_most.fetch_max(now, Relaxed);
            let local = (properties.MemoryPoolPreference != D3D12_MEMORY_POOL_L0).then(|| pool.allocate(bytes));
            Ok(Heap { heap, bytes, _whole: whole, cpu: cpu as usize, twin: None, on_card, _local: local })
        }
    }

    /// Where the processor finds the byte at a title address (as far as its granule goes).
    #[inline]
    pub(crate) fn pointer(&self, address: u64) -> Option<*mut u8> {
        if address >= SPAN {
            return None;
        }
        if self.shown(address).is_some() {
            return Some(address as *mut u8);
        }
        let base = self.granule(address / GRANULE);
        (base != 0).then(|| (base + (address % GRANULE) as usize) as *mut u8)
    }

    /// Copies the bytes at a title address to `to`. `false`: there is no memory behind some of them.
    ///
    /// # Safety
    /// `to` has room for `len` bytes, and nobody writes the bytes meanwhile.
    pub(crate) unsafe fn read(&self, address: u64, to: *mut u8, len: u64) -> bool {
        let mut done = 0;
        while done < len {
            let at = address + done;
            let n = (GRANULE - at % GRANULE).min(len - done);
            let Some(from) = self.pointer(at) else { return false };
            // SAFETY: inside one granule, which has memory; the caller's for the other side.
            unsafe { std::ptr::copy_nonoverlapping(from, to.add(done as usize), n as usize) };
            done += n;
        }
        true
    }

    /// VODKA Continued, 2026-12-28. Without ReBAR the queue coalesces
    /// writebacks. Count the sent ranges, not the earlier staging writes.
    pub(super) fn copied_bytes(&self) -> u64 {
        let mirrored = match &self.mapper.twins {
            Some(twins) => twins.copied_bytes(),
            None => self.cached().map_or(0, Cached::copied_bytes),
        };
        mirrored.wrapping_add(self.counts.copied.load(Relaxed))
    }

    /// Copies the processor's bytes at `from` to a title address on the card.
    ///
    /// # Safety
    /// `from` is readable for `len` bytes.
    pub(crate) unsafe fn write(&self, address: u64, from: *const u8, len: u64) -> Result<(), String> {
        self.back(address, len)?;
        let mut copied = Direct { bytes: 0, total: &self.counts.copied };
        let mut done = 0u64;
        while done < len {
            let at = address + done;
            let n = (GRANULE - at % GRANULE).min(len - done);
            let to = match self.pointer(at) {
                Some(to) => to,
                // (It begins in the title's memory, and nobody asked for the rest of it there.)
                None => {
                    self.back(at, n)?;
                    self.pointer(at).ok_or("a granule without memory")?
                }
            };
            // SAFETY: `n` bytes stay in the granule; the source is the caller's.
            let from = unsafe { from.add(done as usize) };
            // (Memory shown in place is its own source.)
            if from != to {
                // SAFETY: as above; what is not the same place does not overlap.
                unsafe { std::ptr::copy_nonoverlapping(from, to, n as usize) };
                self.wrote(at, to as usize, n);
                if self.mapper.twins.is_none() || self.in_arena(at) {
                    let mirrored = self.cached().map_or(0, |c| c.mirrored(to as usize, n as usize));
                    copied.bytes += n - mirrored as u64;
                }
                if let Some(p) = self.part(at / STEP) {
                    p.written[(at % STEP / GRANULE) as usize].fetch_add(1, Release);
                }
            }
            done += n;
        }
        self.in_place(address, len);
        self.counts.writes.fetch_add(1, Relaxed);
        self.counts.written.fetch_add(len, Relaxed);
        Ok(())
    }

    /// Where the card's memory behind the title's addresses goes, for people: what somebody holds, what nobody holds and is there all the same (the
    /// longest stretches of it by name), and tiles with nothing in them.
    pub(crate) fn owners(&self) -> String {
        let b = self.lock();
        let mut loose: Vec<u64> = b.places.keys().copied().filter(|g| !b.held.contains_key(g)).collect();
        loose.sort_unstable();
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for &g in &loose {
            match runs.last_mut() {
                Some((from, n)) if *from + *n == g => *n += 1,
                _ => runs.push((g, 1)),
            }
        }
        let whole: u64 = b.heaps.iter().filter(|t| t.heap.is_some() && t.shows.is_empty()).map(|t| t.there().bytes).sum();
        let leaving = b.left.len() as u64;
        let mib = |granules: u64| granules * GRANULE >> 20;
        let mut text = format!(
            "{} MiB held, {} MiB held by nobody in {} stretches ({} MiB of that leaves within some frames), {} MiB in tiles with nothing in them, {} MiB in heaps that are somebody's as a whole, \
             {} MiB ever mapped beside that\n",
            mib(b.held.len() as u64),
            mib(loose.len() as u64),
            runs.len(),
            mib(leaving),
            mib(b.free.len() as u64),
            whole >> 20,
            super::views::MAPPED.load(Relaxed) >> 20
        );
        runs.sort_unstable_by_key(|r| std::cmp::Reverse(r.1));
        for (from, n) in runs.iter().take(60) {
            text += &format!("{:#x} {} KiB\n", from * GRANULE, n * GRANULE >> 10);
        }
        drop(b);
        if let Some(a) = self.arena.get() {
            // What of the frames' data has anything but noughts in it: by the MiB, how many sixteenths.
            // SAFETY: all of it is mapped for good. (That somebody writes meanwhile changes nothing here.)
            let used = |g: u64| (0..GRANULE / 8).any(|n| unsafe { ((a.cpu + g * GRANULE) as *const u64).add(n as usize).read_volatile() } != 0);
            let all: Vec<bool> = (0..a.len / GRANULE).map(used).collect();
            let some = |of: &[bool]| of.iter().filter(|&&u| u).count() as u64 * GRANULE >> 20;
            let (card, rest) = all.split_at((a.on_card / GRANULE) as usize);
            text += &format!("frames' data: {} of {} MiB on the card were written ever, {} of {} MiB of the rest\n", some(card), a.on_card >> 20, some(rest), (a.len - a.on_card) >> 20);
            text += &all.chunks(16).map(|c| c.iter().filter(|&&u| u).count().to_string()).collect::<Vec<_>>().join(" ");
            text.push('\n');
        }
        text
    }

    /// The counters in one line.
    pub(crate) fn line(&self) -> String {
        let c = &self.counts;
        let mib = |v: &AtomicU64| v.load(Relaxed) >> 20;
        let (for_good, (dealt, empty, half)) = {
            let b = self.lock();
            let of = b.heaps.iter().filter(|t| t.heap.is_some() && !t.shows.is_empty());
            let heaps = of.fold((0, 0, 0), |(n, empty, half), t| {
                let used = u64::from(t.used) * GRANULE;
                (n + (HEAP >> 20), empty + u64::from(used == 0), half + u64::from(used != 0 && used < HEAP / 2))
            });
            (b.meant.values().filter(|m| m.named.is_some()).count(), heaps)
        };
        format!(
            "space: {} MiB behind addresses, {} MiB in heaps ({dealt} of them dealt out in pieces: {empty} heaps empty, {half} not half full; {} made ahead, {} \
             when needed at once; at most {}; {} went back; {} mappings, {} ms, {} granules over a seam), {} writes with {} MiB, {} outside; title memory shown in place: {} blocks, {} MiB, {} opened by their address, {} refused; {} granules of it got the card's instead, {} are named by addresses alone, {} buffers of the card's lay there with others",
            (c.backed.load(Relaxed) - c.given_back.load(Relaxed)) >> 20,
            mib(&c.heaps),
            c.ahead.load(Relaxed),
            c.at_once.load(Relaxed),
            mib(&c.heaps_most),
            c.heaps_gone.load(Relaxed),
            c.mappings.load(Relaxed),
            c.mapping_us.load(Relaxed) / 1000,
            c.over_seams.load(Relaxed),
            c.writes.load(Relaxed),
            mib(&c.written),
            c.outside.load(Relaxed),
            c.shows.load(Relaxed),
            mib(&c.shown),
            c.by_address.load(Relaxed),
            c.not_shown.load(Relaxed),
            c.instead.load(Relaxed),
            for_good,
            c.with_others.load(Relaxed)
        ) + &format!(
            "; {} granules with a second address, {} constants without one, {} granules in windows for texels of 12 bytes",
            c.second.load(Relaxed),
            c.no_second.load(Relaxed),
            c.earlier.load(Relaxed)
        )
            + &self.arena.get().map_or(String::new(), |b| {
                let cached = b.cached.as_ref().map_or(String::new(), |c| format!(", the last {} MiB with a copy on the card: {}", c.len() >> 20, c.line()));
                format!("; the frames' data: {} MiB of the card's and {} MiB of ordinary memory{cached}", b.on_card >> 20, (b.len - b.on_card) >> 20)
            })
            + "; "
            + &self.mapper.line()
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::ProcessStatus::{K32GetPerformanceInfo, PERFORMANCE_INFORMATION};

    use super::*;
    use crate::render::testgpu::Gpu;

    #[test]
    fn places_keep_window_order_and_every_bit_of_the_granule() {
        let mut keys = Vec::new();
        for step in [0, 1, (SPAN / STEP - 1) as u32] {
            for shift in [0, 1, 2] {
                for granule in [0, 1, 32767, 32768, 65535, 65536, u32::MAX] {
                    let key = Place::new(step, shift, granule);
                    assert_eq!(key.window(), (step, shift));
                    assert_eq!(key.granule(), granule);
                    keys.push(key);
                }
            }
        }
        assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
        let mut map = Map::default();
        for (i, &key) in keys.iter().enumerate() {
            assert_eq!(map.insert(key, i), None);
        }
        for (i, &key) in keys.iter().enumerate() {
            assert_eq!(map.remove(&key), Some(i));
        }
    }

    #[test]
    fn a_partial_direct_write_counts_only_the_completed_granules() {
        let total = AtomicU64::new(0);
        let write = |parts: &[Option<u64>]| {
            let mut copied = Direct { bytes: 0, total: &total };
            for &part in parts {
                copied.bytes += part?;
            }
            Some(())
        };
        assert_eq!(write(&[Some(GRANULE), None, Some(4)]), None);
        assert_eq!(total.load(Relaxed), GRANULE);
        assert_eq!(write(&[Some(5), Some(7)]), Some(()));
        assert_eq!(total.load(Relaxed), GRANULE + 12);
    }

    #[test]
    fn a_disjoint_block_skips_the_scan_but_an_overlap_keeps_the_first_match() {
        let blocks = [(0, 10, true), (10, 20, true), (20, 30, true), (30, 40, true), (40, 50, true), (32, 60, false)];
        let find = |address, end, tag| covering(address, end, blocks.len(), || tag, |n| blocks[n]).ok();
        assert_eq!(covering(42, 61, blocks.len(), || 0, |n| blocks[n]), Err((60, u64::MAX)));
        assert_eq!(covering(19, 25, blocks.len(), || 0, |n| blocks[n]), Err((20, 20)));
        for flags in [0, LOOSE, NAMED] {
            assert_eq!(covering(41, 50, blocks.len(), || 5 | flags, |n| {
                assert_eq!(n, 4, "unrelated block");
                blocks[n]
            }), Ok(4));
            assert_eq!(find(42, 46, 6 | flags), Some(4));
            assert_eq!(find(42, 51, 5 | flags), Some(5));
            assert_eq!(find(42, 61, 5 | flags), None);
            assert_eq!(find(50, 51, flags), Some(5));
            assert_eq!(find(42, 43, 7 | flags), Some(4));
        }
    }

    /// Different bytes for every place: a command that takes a wrong one must not find the same.
    fn bytes_of(n: usize, len: u32) -> Vec<u8> {
        (0..len).map(|i| (i.wrapping_mul(31).wrapping_add(n as u32 * 0x9e37) >> 3) as u8 ^ n as u8).collect()
    }

    #[test]
    fn the_player_can_turn_writing_in_place_off() {
        assert!(["off", "0", " OFF ", "false", "no"].into_iter().all(turned_off));
        assert!(["on", "1", "auto", ""].into_iter().all(|v| !turned_off(v)));
    }

    #[test]
    fn rebar_mode_and_probe_decision_handle_capped_or_spilled_upload_heaps() {
        assert_eq!(rebar_mode(None), RebarMode::Auto);
        assert_eq!(rebar_mode(Some("")), RebarMode::Auto);
        assert_eq!(rebar_mode(Some("auto")), RebarMode::Auto);
        assert_eq!(rebar_mode(Some("on")), RebarMode::Auto);
        assert_eq!(rebar_mode(Some("off")), RebarMode::Off);
        assert_eq!(rebar_mode(Some(" 0 ")), RebarMode::Off);
        assert_eq!(rebar_mode(Some("false")), RebarMode::Off);
        assert_eq!(rebar_mode(Some("no")), RebarMode::Off);
        assert_eq!(rebar_mode(Some("force")), RebarMode::Force);
        assert_eq!(rebar_mode(Some(" FORCED ")), RebarMode::Force);

        let mb = 1u64 << 20;
        // Bypass UMA / software adapters (no PCIe BAR1 aperture).
        assert!(!should_bypass_bar1_probe(false, false));
        assert!(should_bypass_bar1_probe(true, false));
        assert!(should_bypass_bar1_probe(false, true));
        assert!(should_bypass_bar1_probe(true, true));

        // Sizing uses raw system budget (> 256 MiB even on 4 GiB dGPUs); admission uses effective cap.
        assert_eq!(gpu_upload_probe_size(15_280 * mb), 512 * mb);
        assert_eq!(gpu_upload_probe_size(3_400 * mb), 320 * mb);
        assert_eq!(gpu_upload_probe_admitted(15_280 * mb, 15_280 * mb, 500 * mb), Some(512 * mb));
        assert_eq!(gpu_upload_probe_admitted(15_280 * mb, 15_280 * mb, 14_500 * mb), None);
        assert_eq!(gpu_upload_probe_admitted(3_400 * mb, 3_400 * mb, 500 * mb), Some(320 * mb));
        assert_eq!(gpu_upload_probe_admitted(3_400 * mb, 3_400 * mb, 3_000 * mb), None);
        // 7168 MiB raw / 6144 MiB used admits 512 MiB without a cap, skips with a 6656 MiB cap.
        assert_eq!(gpu_upload_probe_admitted(7_168 * mb, 7_168 * mb, 6_144 * mb), Some(512 * mb));
        assert_eq!(gpu_upload_probe_admitted(7_168 * mb, 6_656 * mb, 6_144 * mb), None);

        // Decision: real ReBAR stays in LOCAL; capped/610.47-style spill hits NON_LOCAL or fails CreateHeap/Map;
        // zero deltas on both segments are Inconclusive (lazy accounting) rather than a confirmed spill.
        assert_eq!(classify_gpu_upload_probe(512 * mb, true, 512 * mb, 0), ProbeOutcome::Local);
        assert_eq!(classify_gpu_upload_probe(512 * mb, true, 480 * mb, 32 * mb), ProbeOutcome::Local);
        assert_eq!(classify_gpu_upload_probe(512 * mb, false, 512 * mb, 0), ProbeOutcome::SpilledOrFailed);
        assert_eq!(classify_gpu_upload_probe(512 * mb, true, 0, 512 * mb), ProbeOutcome::SpilledOrFailed);
        assert_eq!(classify_gpu_upload_probe(512 * mb, true, 300 * mb, 212 * mb), ProbeOutcome::SpilledOrFailed);
        assert_eq!(classify_gpu_upload_probe(512 * mb, true, 128 * mb, 0), ProbeOutcome::SpilledOrFailed);
        assert_eq!(classify_gpu_upload_probe(512 * mb, true, 0, 0), ProbeOutcome::Inconclusive);
        assert_eq!(classify_gpu_upload_probe(0, true, 0, 0), ProbeOutcome::SpilledOrFailed);
    }

    /// Run the tests with `LARP_RESIZABLE_BAR=off` as well: then this says that they had the other memory.
    #[test]
    fn what_the_processor_writes_lies_where_it_was_wanted() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let mapped = Mapped::new(&gpu.device, GRANULE).expect("memory");
        let mut heap = D3D12_HEAP_PROPERTIES::default();
        // SAFETY: a plain question about a live buffer.
        unsafe { mapped.resource.GetHeapProperties(Some(&mut heap), None) }.expect("its memory");
        assert_eq!(heap.Type == D3D12_HEAP_TYPE_GPU_UPLOAD, in_place(&gpu.device));
        if std::env::var("LARP_RESIZABLE_BAR").is_ok_and(|v| turned_off(&v)) {
            assert!(!in_place(&gpu.device));
        }
    }

    #[test]
    fn resolve_any_matches_place_room_and_va() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let addr = (7u64 << 30) + 0x120;
        let (r, at, room, va) = space.resolve_any(addr).expect("resolved");
        let (r2, at2) = space.place(addr).expect("place");
        assert_eq!(r, r2);
        assert_eq!(at, at2);
        assert_eq!(room, space.room(addr));
        assert_eq!(va, space.va(addr));
        assert!(space.resolve_any(SPAN).is_none());
        // Also cover the shown-in-place (`block != 0`) branch.
        // SAFETY: dedicated allocation freed below after the test finishes.
        let mem = unsafe { VirtualAlloc(None, GRANULE as usize, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) };
        if !mem.is_null() {
            let shown_addr = mem as u64 + 0x40;
            if space.show(shown_addr, 256, Wants::Perhaps).is_ok_and(|ok| ok) {
                let (sr, sat, sroom, sva) = space.resolve_any(shown_addr).expect("resolved shown");
                let (sr2, sat2) = space.place(shown_addr).expect("place shown");
                assert_eq!(sr, sr2);
                assert_eq!(sat, sat2);
                assert_eq!(sroom, space.room(shown_addr));
                assert_eq!(sva, space.va(shown_addr));
            }
            // SAFETY: matches VirtualAlloc above, and `space` is dropped before returning.
            drop(space);
            unsafe { let _ = VirtualFree(mem, 0, MEM_RELEASE); }
        }
    }

    #[test]
    fn backing_checks_include_holes_and_the_first_byte_across_a_seam() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let seam = 5 * STEP;
        let start = seam - 3 * GRANULE;
        space.back(start, 1).expect("first granule");
        space.back(seam - 1, 1).expect("third granule");
        assert!(space.backed(start, GRANULE));
        assert!(!space.backed(start + GRANULE, 0));
        assert!(!space.backed(start, 3 * GRANULE));
        assert_eq!(space.known_bytes(start + 1, 3 * GRANULE - 1), None);
        space.back(start + GRANULE, 1).expect("middle granule");
        assert!(space.backed(start + GRANULE, 0));
        assert!(space.known_bytes(start + 1, 3 * GRANULE - 1).is_some());
        space.back(seam, 1).expect("next window");
        assert!(space.backed(seam, 1));
        assert!(!space.backed(start, 3 * GRANULE + 1));
        space.back(seam - 1, 2).expect("both windows");
        assert!(space.backed(start, 3 * GRANULE + 1));
        drop(space); // Submit and settle the pending mappings before checking the debug queue.
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    #[test]
    fn records_beside_each_other_are_in_one_buffer_only_inside_it() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let seam = 5 * STEP;
        space.back(seam - 64, 128).expect("both sides of a seam");
        space.back(seam + 2 * GRANULE, 1).expect("one with a hole before it");
        assert!(space.in_one_buffer(seam, seam + 64, 12));
        assert!(!space.in_one_buffer(seam - 64, seam, 12), "another window's buffer");
        assert!(!space.in_one_buffer(seam + 2 * GRANULE - 64, seam + 2 * GRANULE, 12), "no memory in front");
        assert!(!space.in_one_buffer(0, 64, 12));
        let arena = 9 * STEP + GRANULE;
        space.back(arena - GRANULE, 1).expect("memory before the frames' data");
        space.arena(arena, 1 << 20, 1 << 19, 1 << 19).expect("the frames' data");
        assert!(space.in_one_buffer(arena, arena + 64, 12));
        assert!(!space.in_one_buffer(arena - 64, arena, 12), "what lies before the frames' data");
        drop(space);
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    #[test]
    fn what_lies_high_has_a_short_address_with_the_same_bytes() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let gib = 1u64 << 30;
        assert_eq!(space.short(0x2ff3_0100, 256), Some(0x2ff3_0100), "what is low is its own");
        // Written first, then named; named first, then written; over a granule's end.
        let places = [(5 * gib + 0x100, 256u64), (9 * gib + 0x2_0400, 1024), (7 * gib + GRANULE - 512, 1024)];
        let all: Vec<Vec<u8>> = places.iter().enumerate().map(|(n, p)| bytes_of(n, p.1 as u32)).collect();
        // SAFETY: our own vectors, here and below.
        unsafe { space.write(places[0].0, all[0].as_ptr(), places[0].1) }.expect("written");
        let short: Vec<u64> = places.iter().map(|&(a, n)| space.short(a, n).expect("a short address")).collect();
        for (n, &(address, len)) in places.iter().enumerate().skip(1) {
            unsafe { space.write(address, all[n].as_ptr(), len) }.expect("written");
        }
        for (n, &(address, len)) in places.iter().enumerate() {
            assert!(short[n] + len <= SHORT && short[n] % GRANULE == address % GRANULE);
            let (window, at) = space.place(short[n]).expect("a window");
            assert!(gpu.read_buffer(window, at, len) == all[n], "place {n}: other bytes at its short address");
            assert_eq!(space.short(address, len), Some(short[n]), "it stays the same");
            assert_eq!(space.known_bytes(address, len), Some((space.va(address), short[n])));
        }
        // Another in the same granule shares it, found without the lock.
        {
            let _held = space.lock();
            assert_eq!(space.short(places[0].0 + 256, 256), Some(short[0] + 256));
        }
        assert_eq!(space.counts.second.load(Relaxed), 4);
        // Memory that goes takes its second address along, and what comes there next is seen there again.
        space.hold(places[0].0, 256).expect("held");
        space.let_go(places[0].0, 256);
        (0..FRAMES + 1).for_each(|_| space.frame());
        assert_eq!(space.counts.second.load(Relaxed), 3);
        assert_eq!(space.known_bytes(places[0].0, 256), None);
        let again = bytes_of(9, 256);
        assert_eq!(space.part(places[0].0 / STEP).unwrap().slots[(places[0].0 % STEP / GRANULE) as usize].second.load(Relaxed), 0);
        let named = space.short(places[0].0, 256).expect("a short address");
        unsafe { space.write(places[0].0, again.as_ptr(), 256) }.expect("written");
        let (window, at) = space.place(named).expect("a window");
        assert!(gpu.read_buffer(window, at, 256) == again);
        let said = gpu.complaints();
        assert!(said.is_empty(), "{}", said.join(" | "));
        println!("{}", space.line());
    }

    /// What the card wrote: read in place where the processor can, else fetched from the card.
    fn on_card(space: &Space, gpu: &Gpu, address: u64, len: u64) -> Vec<u8> {
        if in_place(&gpu.device) {
            let p = space.pointer(address).expect("memory");
            // SAFETY: bytes inside one granule, which has memory.
            return unsafe { std::slice::from_raw_parts(p, len as usize) }.to_vec();
        }
        let (window, at) = space.place(address).expect("a window");
        gpu.read_buffer(window, at, len)
    }

    #[test]
    fn what_the_processor_writes_the_card_reads_at_the_same_address_and_back() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let gib = 1u64 << 30;
        // Over a granule's end, the same places 4 GiB apart, over the seam of two windows, right behind it, and at the top.
        let places =
            [gib + 4, 5 * gib + 4, 9 * gib + 4, 5 * GRANULE - 8, 4 * gib + 12, 6 * gib - 32_768, 6 * gib + 16_384, 31 * gib, 2925 * gib + 8, SPAN - 70_000];
        let all: Vec<Vec<u8>> = (0..places.len()).map(|n| bytes_of(n, 70_000)).collect();
        for (&address, bytes) in places.iter().zip(&all) {
            // SAFETY: our own vector.
            unsafe { space.write(address, bytes.as_ptr(), bytes.len() as u64) }.expect("written");
        }
        // The place behind the seam was written last, through the other window, and lies inside the one over it.
        let mut over = all[5].clone();
        over[49_152..].copy_from_slice(&all[6][..70_000 - 49_152]);
        for (n, &address) in places.iter().enumerate() {
            let want = if n == 5 { &over } else { &all[n] };
            let (window, at) = space.place(address).expect("a window");
            assert!(gpu.read_buffer(window, at, 70_000) == *want, "place {n} at {address:#x}: the card read something else");
        }
        // The card writes, the processor reads its bytes in place.
        for (n, &address) in places.iter().enumerate().filter(|(n, _)| *n != 6) {
            let turned: Vec<u8> = all[n].iter().map(|b| !b).collect();
            let (window, at) = space.place(address).expect("a window");
            gpu.write_buffer(window, at, &turned);
            assert_eq!(on_card(&space, &gpu, address, 8), turned[..8], "at {address:#x}, read in place");
        }
        assert!(space.counts.over_seams.load(Relaxed) == 1 && space.back(SPAN - 4, 8).is_err() && !Space::holds(0, 4));
        assert!(space.place(60 * gib).is_none() && space.va(60 * gib) == 0);
        assert!(space.place_of_any(60 * gib + 8).is_some_and(|p| p.1 == 8) && !space.backed(60 * gib, 4) && space.place_of_any(SPAN).is_none());
        println!("{}", space.line());
    }

    /// A buffer goes, another comes to its place and goes as well: lists in flight still read that one, however long ago the first one went.
    #[test]
    fn memory_that_was_left_twice_stays_as_long_as_after_the_second_time() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let a = 3u64 << 30;
        for between in 0..FRAMES {
            space.hold(a, 100).expect("held");
            let short = space.second(a, 100);
            space.let_go(a, 100);
            space.hold(a, 200).expect("held again");
            space.hold(a + 256, 100).expect("second holder of the same granule");
            space.let_go(a + 256, 100);
            (0..between).for_each(|_| space.frame());
            space.let_go(a, 200);
            for n in 0..FRAMES {
                if let Some(at) = short {
                    assert_eq!(space.second(a, 100), Some(at));
                    assert_eq!(space.counts.second.load(Relaxed), 1);
                }
                assert!(space.backed(a, 4), "gone {n} frames after it was left, {between} after it was left before");
                space.frame();
            }
            assert!(!space.backed(a, 4), "nobody has it any more");
            assert_eq!(space.counts.second.load(Relaxed), 0);
        }
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    #[test]
    fn memory_goes_with_the_last_buffer_and_serves_the_next() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let (a, b) = (3u64 << 30, 40u64 << 30);
        // Two buffers share a granule; the first one's end leaves it to the other.
        space.hold(a, 3 * GRANULE + 100).expect("held");
        space.hold(a + 3 * GRANULE + 256, 1000).expect("held");
        space.let_go(a, 3 * GRANULE + 100);
        for _ in 0..FRAMES {
            assert!(space.backed(a, 4), "lists in flight still read it");
            space.frame();
        }
        assert!(!space.backed(a, 4) && !space.backed(a + 2 * GRANULE, 4) && space.backed(a + 3 * GRANULE, 1256));
        // Held again before it left: it stays.
        space.let_go(a + 3 * GRANULE + 256, 1000);
        space.hold(a + 3 * GRANULE, 8).expect("held");
        (0..2 * FRAMES).for_each(|_| space.frame());
        assert!(space.backed(a + 3 * GRANULE, 8));
        // What was given back serves another address, and the first one gets other memory when it is used again.
        let all: Vec<Vec<u8>> = (0..2).map(|n| bytes_of(n + 40, 3 * GRANULE as u32)).collect();
        for (&address, bytes) in [b, a].iter().zip(&all) {
            // SAFETY: our own vector.
            unsafe { space.write(address, bytes.as_ptr(), bytes.len() as u64) }.expect("written");
        }
        for (&address, bytes) in [b, a].iter().zip(&all) {
            let (window, at) = space.place(address).expect("a window");
            assert!(gpu.read_buffer(window, at, bytes.len() as u64) == *bytes, "at {address:#x}");
        }
        assert_eq!((space.counts.heaps.load(Relaxed), space.counts.given_back.load(Relaxed)), ((7 * GRANULE).next_multiple_of(HEAP), 3 * GRANULE));
        println!("{}", space.line());
    }

    /// Times for people: what heaps of several sizes cost.
    #[test]
    #[ignore = "a measurement"]
    fn what_a_heap_costs() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let window = space.window(9).expect("a window").resource.clone();
        for kib in [64u64, 128, 256, 512, 1024, 4096, 16384] {
            let (bytes, count) = (kib << 10, ((512 << 10) / kib).min(512));
            let began = std::time::Instant::now();
            let heaps: Vec<Heap> = (0..count).map(|_| space.heap_of(bytes, upload(&space.device), D3D12_HEAP_FLAG_CREATE_NOT_ZEROED).expect("a heap")).collect();
            let made = began.elapsed();
            let mut b = space.lock();
            let first = b.heaps.len() as u32;
            b.heaps.extend(heaps.into_iter().map(Tiles::whole));
            let tiles = (bytes / GRANULE) as u32;
            let began = std::time::Instant::now();
            for n in 0..count as u32 {
                space.map(&mut b, vec![Run { window: 9, earlier: 0, to: 0, heap: first + n, from: 0, tiles: tiles.min(16) }]).expect("mapped");
                space.mapper.tell().expect("told");
            }
            let mapped = began.elapsed();
            crate::render::mapper::tests::before(&gpu.device, &gpu.queue);
            gpu.run(|_| {});
            let gone: Vec<Tiles> = b.heaps.split_off(first as usize);
            drop(b);
            let began = std::time::Instant::now();
            drop(gone);
            let each = |d: std::time::Duration| d.as_secs_f64() * 1e6 / count as f64;
            println!("{kib:5} KiB, {count:3} of them: made in {:6.0} us, mapped in {:5.0} us, gone in {:5.0} us each", each(made), each(mapped), each(began.elapsed()));
        }
        // Scattered tiles one by one, and all at once.
        {
            let heap = space.heap_of(HEAP, upload(&space.device), D3D12_HEAP_FLAG_CREATE_NOT_ZEROED).expect("a heap");
            let rows: Vec<Row> = (0..32).map(|n| Row { to: 2 * n, from: n % (HEAP / GRANULE) as u32, tiles: 1 }).collect();
            let took = |rows: &[Row]| {
                let began = std::time::Instant::now();
                for _ in 0..100 {
                    space.mapper.map(&window, Some(&heap.heap), rows);
                    space.mapper.tell().expect("told");
                }
                began.elapsed().as_secs_f64() * 1e4
            };
            println!("a mapping's call with its signal {:.1} us, with 32 rows {:.1} us", took(&rows[..1]), took(&rows));
            space.mapper.settle();
        }
        drop(window);
        // Memory only the card sees, alone and with textures.
        for mib in [1u64, 2, 8, 64] {
            let count = (512 / mib).min(64);
            let desc = D3D12_HEAP_DESC {
                SizeInBytes: mib << 20,
                Properties: D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() },
                Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS | D3D12_HEAP_FLAG_CREATE_NOT_ZEROED,
                ..Default::default()
            };
            let began = std::time::Instant::now();
            let all: Vec<ID3D12Heap> = (0..count)
                .map(|_| {
                    let mut h = None;
                    // SAFETY: a plain creation.
                    unsafe { gpu.device.CreateHeap(&desc, &mut h) }.unwrap();
                    h.unwrap()
                })
                .collect();
            let made = began.elapsed();
            let began = std::time::Instant::now();
            drop(all);
            let each = |d: std::time::Duration| d.as_secs_f64() * 1e6 / count as f64;
            println!("{mib:3} MiB of the card's alone: made in {:6.0} us, gone in {:5.0} us each", each(made), each(began.elapsed()));
        }
        for (name, side, format, flags) in [("1024 depth", 1024u32, 53u32, 2u32), ("2048 colour", 2048, 10, 1), ("2048 for shaders", 2048, 10, 4), ("256 for shaders", 256, 28, 4)] {
            let textures = super::super::textures::Textures::new(&gpu.device).unwrap();
            let shape = [3, 0, 0, 0, side, 0, side, 1 | 1 << 16, format, 1, 0, 0, flags, 0u32];
            let began = std::time::Instant::now();
            (0..32).for_each(|n| drop(textures.of(0x1000 * (n + 1), &shape).expect("a texture")));
            println!("{name}: {:.0} us each; {}", began.elapsed().as_secs_f64() * 1e6 / 32.0, textures.line().chars().take(40).collect::<String>());
        }
    }

    #[test]
    fn heaps_on_the_card_have_high_priority() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        card::PRIORITIES.take();
        let _heap = space.on_card(HEAP, D3D12_HEAP_FLAG_NONE).expect("a heap");
        assert_eq!(card::PRIORITIES.take(), [D3D12_RESIDENCY_PRIORITY_HIGH]);
        let _mapped = space.heap(HEAP).expect("a mapped heap");
        let priorities = if in_place(&gpu.device) { vec![D3D12_RESIDENCY_PRIORITY_HIGH] } else { Vec::new() };
        assert_eq!(card::PRIORITIES.take(), priorities);
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    #[test]
    fn only_the_last_empty_entry_can_retire_a_heap() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let mut b = space.lock();
        for _ in 0..SPARE + 2 {
            space.deal(&mut b, space.heap(HEAP).expect("a heap"));
        }
        // Heap zero ran empty twice. Its first entry must yield to heaps one and two.
        for n in (0..SPARE as u32 + 2).chain([0]) {
            let entry = b.heaps[n as usize].emptied(0, n);
            b.empty.push_back(entry);
        }
        space.heaps_go(&mut b, KEPT);
        assert_eq!(b.vacant.iter().copied().collect::<Vec<_>>(), [1, 2]);
        assert_eq!(b.gone.len(), 2);
        assert_eq!(b.empty.len(), SPARE);
        assert_eq!(b.empty.back().unwrap().1, 0);
        // Spare entries are counted again. A reused heap number starts with no entries.
        space.deal(&mut b, space.heap(HEAP).expect("a replacement"));
        assert_eq!(b.heaps[1].queued, 0);
        space.heaps_go(&mut b, 2 * KEPT);
        assert!(b.heaps[3].heap.is_none());
        assert_eq!(b.gone.len(), 3);
        assert_eq!(b.empty.len(), SPARE - 1);
        assert!(b.empty.iter().all(|&(_, n, _)| b.heaps[n as usize].queued == 1));
    }

    #[test]
    fn heaps_with_nothing_in_them_go_back_and_nothing_leads_to_them() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        // So many stay in any case: they are used by something, and let go at the end only.
        let spare = 60u64 << 30;
        space.hold(spare, SPARE as u64 * HEAP).expect("held");
        let there = || (space.counts.heaps.load(Relaxed) / HEAP - SPARE as u64, space.counts.heaps_gone.load(Relaxed));
        let frames = |n: u64| (0..n).for_each(|_| space.frame());
        let put = |address: u64, seed: usize, len: u32| {
            space.hold(address, len.into()).expect("held");
            let bytes = bytes_of(seed, len);
            // SAFETY: our own vector.
            unsafe { space.write(address, bytes.as_ptr(), len.into()) }.expect("written");
            bytes
        };
        let seen = |address: u64, len: u64| {
            let (window, at) = space.place(address).expect("a window");
            gpu.read_buffer(window, at, len)
        };
        // The first fills a heap. The second lies in two others, over a seam between two windows, and has a second address and one for texels
        // of twelve bytes.
        let (a, b, c) = (3u64 << 30, (40u64 << 30) - HEAP, 50u64 << 30);
        put(a, 1, HEAP as u32);
        let of_b = put(b, 2, (HEAP + 4 * GRANULE) as u32);
        let before = b / STEP * STEP + STEP;
        assert_eq!(before, 40 << 30);
        let short = space.short(b, 64).expect("a second address");
        assert!(seen(short, 64) == of_b[..64]);
        let (twelve, at, _) = (0..3).filter_map(|n| space.on_twelve(b + 4 * n, 24)).find(|(w, ..)| w.as_raw() != space.place(b).unwrap().0.as_raw()).expect("another window");
        assert_eq!(at % 12, 0);
        assert_eq!(there(), (3, 0));
        // Both go. The third lies in the first heap then, and takes the second address the second one had. (The spare ones are empty as well: of
        // all with nothing in them so many stay.)
        space.let_go(a, HEAP);
        space.let_go(b, HEAP + 4 * GRANULE);
        frames(FRAMES);
        let of_c = put(c, 3, 100);
        assert_eq!(space.short(c, 64), Some(short), "a second address is used again");
        assert!(seen(short, 64) == of_c[..64]);
        assert!(seen(b + GRANULE, 64) == of_b[GRANULE as usize..][..64], "nobody reads there, but it is still to be seen");
        space.let_go(spare, SPARE as u64 * HEAP);
        frames(FRAMES + KEPT - 1);
        assert_eq!(there(), (3, 0));
        frames(FRAMES + 1);
        // (When the queue has come by: it is told of what was mapped when lists are submitted.)
        assert_eq!(there(), (3, 0));
        gpu.run(|_| {});
        frames(1);
        assert_eq!(there(), (1, 2), "two of the fourteen empty ones went");
        for from in [b + GRANULE, before + GRANULE] {
            assert_eq!(seen(from, 64), vec![0; 64], "nothing is behind {from:#x}");
        }
        assert_eq!(gpu.read_buffer(twelve, at, 24), vec![0; 24]);
        assert!(seen(short, 64) == of_c[..64] && seen(c, 100) == of_c, "what leads elsewhere by now stays");
        // Used again, they have memory again, and a new heap has the number of one that went.
        let more = 2 + SPARE as u64;
        let of_b = put(b, 4, (more * HEAP) as u32);
        assert!(seen(b, 3 * HEAP / 2) == of_b[..(3 * HEAP / 2) as usize]);
        assert!(seen(before, HEAP) == of_b[HEAP as usize..2 * HEAP as usize]);
        assert!(seen(b + (more - 1) * HEAP, 64) == of_b[((more - 1) * HEAP) as usize..][..64]);
        assert!(seen(short, 64) == of_c[..64]);
        assert_eq!((there(), space.lock().heaps.len()), ((3, 2), SPARE + 3));
        println!("{}", space.line());
        let said = gpu.complaints();
        assert!(said.is_empty(), "{said:?}");
    }

    #[test]
    fn heaps_are_made_ahead_and_let_go_by_another_thread() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        space.worker.store(true, Release);
        let c = &space.counts;
        let now = || [&c.ahead, &c.at_once, &c.heaps_gone].map(|n| n.load(Relaxed));
        // (The rounds of that thread, one by one.)
        let work = || while space.round(false).expect("a round") {};
        work();
        let low = (LOW as u64 * GRANULE).div_ceil(HEAP);
        assert_eq!(now(), [low, 0, 0]);
        // Whoever takes no more than is there makes nothing; what was taken is made up for. Who takes more makes the rest themselves.
        let a = 3u64 << 30;
        space.hold(a, low * HEAP).expect("held");
        assert_eq!(now(), [low, 0, 0]);
        work();
        assert_eq!(now(), [2 * low, 0, 0]);
        space.hold(a + (1 << 30), (low + 1) * HEAP).expect("held");
        assert_eq!(now(), [2 * low, 1, 0]);
        // Everything goes, in time; the frames only say so, and the thread does it.
        space.let_go(a, low * HEAP);
        space.let_go(a + (1 << 30), (low + 1) * HEAP);
        (0..FRAMES + KEPT).for_each(|_| space.frame());
        gpu.run(|_| {});
        std::thread::sleep(std::time::Duration::from_millis(50));
        space.frame();
        assert_eq!(now(), [2 * low, 1, 0]);
        space.retire_unmapped(|| false);
        assert_eq!(now(), [2 * low, 1, 0]);
        space.retire_unmapped(|| true);
        assert_eq!(now(), [2 * low, 1, 1]);
        work();
        assert_eq!(now(), [2 * low, 1, 2 * low + 1 - SPARE as u64]);
        assert_eq!(c.heaps.load(Relaxed), SPARE as u64 * HEAP);
        println!("{}", space.line());
        let said = gpu.complaints();
        assert!(said.is_empty(), "{said:?}");
    }

    #[test]
    fn find_contiguous_pair_matches_bottom_up_top_down_and_interleaved_va_layouts() {
        let card = 124usize << 20;
        let own = 104usize << 20;
        let base = 0x2000_0000_0000usize;
        let id = |x: &usize| *x;
        // Empty owns (attempt 0 after cards.push) and reversed [own][card] adjacency do not match.
        assert_eq!(find_contiguous_pair(&[base], &[], card, id), None);
        assert_eq!(find_contiguous_pair(&[base], &[base - own], card, id), None);
        // Bottom-up: a0 followed immediately by b0.
        assert_eq!(find_contiguous_pair(&[base], &[base + card], card, id), Some((0, 0)));
        // Top-down: a0 at base, b0 below a0, a1 below b0 -> a1 + card == b0.
        let b0 = base - own;
        let a1 = b0 - card;
        assert_eq!(find_contiguous_pair(&[base, a1], &[b0], card, id), Some((1, 0)));
        // Interleaved across holes: b1 lands immediately after earlier a0.
        assert_eq!(find_contiguous_pair(&[base, base + 0x5000_0000], &[base + 0x9000_0000, base + card], card, id), Some((0, 1)));
        // Non-contiguous returns None; overflow does not panic.
        assert_eq!(find_contiguous_pair(&[base, usize::MAX - 16], &[base + card + 65536], card, id), None);
    }

    #[test]
    fn tried_heaps_drop_subtracts_unmatched_bytes_on_early_exit() {
        let total = AtomicU64::new(300);
        // Asymmetric early-exit case (2 cards + 1 own left when second `own` allocation fails): subtracts 2*100 + 1*50 = 250.
        {
            let _tried = TriedHeaps { cards: vec![(), ()], owns: vec![()], card: 100, own: 50, total: &total };
        }
        assert_eq!(total.load(Relaxed), 50);
        // Post-swap_remove match case: 1 unmatched card left subtracts 100 -> 150.
        total.store(250, Relaxed);
        {
            let mut tried = TriedHeaps { cards: vec![(), ()], owns: vec![()], card: 100, own: 50, total: &total };
            let _ = tried.cards.swap_remove(1);
            let _ = tried.owns.swap_remove(0);
        }
        assert_eq!(total.load(Relaxed), 150);
        // Empty drop is a no-op.
        {
            let _tried: TriedHeaps<'_, ()> = TriedHeaps { cards: Vec::new(), owns: Vec::new(), card: 100, own: 50, total: &total };
        }
        assert_eq!(total.load(Relaxed), 150);
    }

    #[test]
    fn in_a_row_succeeds_at_real_arena_sizes_and_balances_heap_accounting() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let (card, own) = (124u64 << 20, 104u64 << 20);
        let allocate = |bytes, kind| space.arena_heap(bytes, kind);
        let local_before = space.counts.buffers.bytes();
        // Verify `in_a_row_virtual` succeeds deterministically across 12 consecutive rounds
        // (including both round 124 MiB and odd 124 MiB + 64..448 KiB real-game sizes, stepping
        // past cached WDDM heap slots) with balanced heap/local accounting.
        if space.mapper.twins.is_none() {
            for (round, extra) in [0, GRANULE, 7 * GRANULE, 0, GRANULE, 0, 7 * GRANULE, 0, GRANULE, 0, 7 * GRANULE, 0].into_iter().enumerate() {
                let c_sz = card + extra;
                let before = space.counts.heaps.load(Relaxed);
                let (a, mem) = space.in_a_row_virtual(c_sz, own, arena_attempts(c_sz, own, None), &allocate)
                    .expect("in_a_row_virtual").expect("contiguous virtual tail");
                assert_eq!(space.counts.heaps.load(Relaxed), before + c_sz, "virtual round {round} heap accounting");
                assert_eq!(mem.0 as usize, a.cpu + c_sz as usize, "virtual round {round} exact contiguity");
                assert_eq!(a.on_card, in_place(&gpu.device), "virtual round {round} on_card matches in_place");
                drop(mem);
                drop(a);
                space.counts.heaps.fetch_sub(c_sz, Relaxed);
                assert_eq!(space.counts.buffers.bytes(), local_before, "virtual round {round} local allocation leaked");
            }
        }
        for round in 0..4 {
            let before = space.counts.heaps.load(Relaxed);
            let heaps = space.in_a_row(card, own, arena_attempts(card, own, None), &allocate).expect("in_a_row");
            assert_eq!(space.counts.heaps.load(Relaxed), before + card + own, "round {round} heap accounting");
            match heaps.as_slice() {
                [(c_len, c), (o_len, o)] => {
                    assert_eq!((*c_len, *o_len, c.bytes, o.bytes), (card, own, card, own));
                    assert_eq!(o.cpu, c.cpu + card as usize, "round {round} contiguous cpu mapping");
                }
                [(all_len, h)] => {
                    assert_eq!((*all_len, h.bytes), (card + own, card + own));
                    assert!(!h.on_card, "round {round} fallback heap must be ordinary memory");
                }
                other => panic!("round {round}: unexpected heap count {}", other.len()),
            }
            drop(heaps);
            space.counts.heaps.fetch_sub(card + own, Relaxed);
            assert_eq!(space.counts.buffers.bytes(), local_before, "round {round} local allocation leaked");
        }
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    #[test]
    fn the_frame_arena_search_reserves_local_room_for_its_copy() {
        let card = 128 << 20;
        let own = (3649 - 2048) * GRANULE;
        assert_eq!(arena_attempts(card, own, None), 13);
        assert_eq!(arena_attempts(card, own, Some(16 << 30)), 13);
        assert_eq!(arena_attempts(card, own, Some(384 << 20)), 1);
        let first = card + own + ARENA_RESERVE;
        assert_eq!(arena_attempts(card, own, Some(first - 1)), 0);
        assert_eq!(arena_attempts(card, own, Some(first)), 1);
        assert_eq!(arena_attempts(card, own, Some(0)), 0);
        assert_eq!(arena_attempts(0, own, Some(384 << 20)), 0);
        assert_eq!(arena_attempts(GRANULE, GRANULE, None), 64);
    }

    #[test]
    fn the_rebar_frame_arena_uses_ordinary_memory_under_pressure() {
        use std::cell::Cell;

        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let seam = 4 * STEP;
        let address = seam - 2834 * GRANULE;
        let len = 3649 * GRANULE;
        let read = 128 << 20;
        for (room, expected_uploads) in [(200 << 20, 0), (384 << 20, 1)] {
            let space = Space::new(&gpu.device).expect("the space");
            if space.mapper.twins.is_some() {
                return;
            }
            let uploads = Cell::new(0);
            let cpu = space.arena_with_heaps(address, len, 216 << 17, read, Some(room), |bytes, kind| {
                if kind == ArenaHeap::Upload {
                    uploads.set(uploads.get() + 1);
                    return Err(HeapError::at("injected upload failure")(E_OUTOFMEMORY.into()));
                }
                space.arena_heap(bytes, kind)
            }).expect("the ordinary backing and GPU copy fit");
            assert_eq!(uploads.get(), expected_uploads);
            assert_eq!(space.arena.get().unwrap().on_card, 0);
            assert_eq!(space.counts.buffers.bytes(), len - read);
            let bytes = bytes_of(13, 64);
            let at = cpu + (seam - address) as usize - 32;
            // SAFETY: this test owns both tiles around the seam.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
            assert!(unsafe { space.written_back(at, bytes.len()) });
            let (window, offset) = space.place(seam - 32).expect("the cross-window backing");
            assert_eq!(gpu.read_buffer(window, offset, 64), bytes);
        }
        let space = Space::new(&gpu.device).expect("the space");
        let failure = space.arena_with_heaps(address, len, 216 << 17, read, Some(len - read - 1), |_, _| {
            panic!("the required GPU copy exceeds the budget");
        });
        assert!(failure.unwrap_err().contains("GPU copy"));
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        println!("verified budget and upload-pressure fallback on the ReBAR arena");
    }

    #[test]
    fn the_paired_rebar_search_releases_candidates_and_keeps_device_errors() {
        use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;

        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        if space.mapper.twins.is_some() {
            return;
        }
        let (card, own) = (4 << 20, 8 << 20);
        for code in [E_OUTOFMEMORY, DXGI_ERROR_DEVICE_REMOVED] {
            let result = space.in_a_row(card, own, 1, &|bytes, kind| {
                if (kind, bytes) == (ArenaHeap::Ordinary, own) {
                    assert_eq!(space.counts.heaps.load(Relaxed), card);
                    return Err(HeapError::at("injected pair failure")(code.into()));
                }
                if kind == ArenaHeap::Ordinary {
                    assert_eq!(space.counts.heaps.load(Relaxed), 0);
                    assert_eq!(space.counts.buffers.bytes(), 0);
                    assert_eq!(code, E_OUTOFMEMORY);
                }
                space.arena_heap(bytes, kind)
            });
            match result {
                Ok(heaps) => {
                    assert_eq!(code, E_OUTOFMEMORY);
                    assert_eq!(heaps.len(), 1);
                    assert!(!heaps[0].1.on_card);
                    space.discard_arena_heaps(heaps);
                }
                Err(why) => assert_eq!(why.code, Some(DXGI_ERROR_DEVICE_REMOVED)),
            }
            assert_eq!(space.counts.heaps.load(Relaxed), 0);
            assert_eq!(space.counts.buffers.bytes(), 0);
        }
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        println!("verified pair allocation failure releases candidates and preserves device loss");
    }

    #[test]
    fn a_rebar_copy_under_pressure_is_retried_after_releasing_the_upload_heap() {
        use std::cell::Cell;

        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        if space.mapper.twins.is_some() {
            return;
        }
        let (len, read) = (16 << 20, 8 << 20);
        let copies = Cell::new(0);
        let address = 4 * STEP - (9 << 20);
        space.arena_with_heaps(address, len, GRANULE, read, Some(384 << 20), |bytes, kind| {
            if kind == ArenaHeap::Copy {
                copies.set(copies.get() + 1);
                if copies.get() == 1 {
                    assert_eq!(space.counts.buffers.bytes(), read);
                    return Err(HeapError::at("injected copy pressure")(E_OUTOFMEMORY.into()));
                }
                assert_eq!(space.counts.buffers.bytes(), 0);
            }
            space.arena_heap(bytes, kind)
        }).expect("the arena fell back and retried its copy");
        assert_eq!(copies.get(), 2);
        assert_eq!(space.arena.get().unwrap().on_card, 0);
        assert_eq!(space.counts.heaps.load(Relaxed), len + (len - read));
        assert_eq!(space.counts.buffers.bytes(), len - read);
        assert!(space.backed_in_window(address, len));
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        println!("verified one GPU copy retry after releasing the ReBAR prefix");
    }

    #[test]
    fn a_failed_frame_arena_copy_does_not_leave_heap_charges() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let _other = space.heap(GRANULE).expect("an unrelated heap");
        let before = space.counts.heaps.load(Relaxed);
        let local = space.counts.buffers.bytes();
        let address = 4 * STEP - (8 << 20);
        let (len, named, read) = (16 << 20, 1 << 20, 8 << 20);
        let failure = space.arena_with_heaps(address, len, named, read, None, |bytes, kind| {
            if kind == ArenaHeap::Copy {
                assert_eq!(bytes, len - read);
                assert!(space.counts.heaps.load(Relaxed) > before);
                return Err(HeapError::other("injected copy heap failure"));
            }
            space.arena_heap(bytes, kind)
        });
        assert_eq!(failure, Err("injected copy heap failure".into()));
        assert_eq!(space.counts.heaps.load(Relaxed), before);
        assert_eq!(space.counts.buffers.bytes(), local);
        assert!(space.arena.get().is_none());
        assert!(!space.backed_in_window(address, len));

        assert!(space.arena(address, len, named, read).is_ok());
        assert!(space.backed_in_window(address, len));
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        println!("verified heap accounting and retry after an injected copy heap failure");
    }

    #[test]
    fn the_frame_arena_is_visible_on_both_sides_of_an_address_seam() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        // Recreate the 228 MiB startup allocation at an arbitrary 2 GiB seam.
        // The seam lands in the part of the arena that the CPU also reads.
        let seam = 4 * STEP;
        let address = seam - 2834 * GRANULE;
        let len = 3649 * GRANULE;
        let cpu = space
            .arena(address, len, 216 << 17, 128 << 20)
            .expect("the frame arena");
        assert!(space.backed_in_window(address, len));
        assert_eq!(space.counts.over_seams.load(Relaxed), 3649 - 2834);
        assert!(space.known_bytes(seam + 16, 16).is_some());

        let bytes = bytes_of(7, 96);
        let write_at = cpu + (seam - address) as usize - 32;
        // SAFETY: this test owns the arena, including both tiles.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), write_at as *mut u8, bytes.len()) };
        assert!(unsafe { space.written_back(write_at, bytes.len()) });
        let (first, start) = space.place(seam - 32).expect("the first window");
        let (next, offset) = space.place(seam).expect("the following window");
        assert_eq!(gpu.read_buffer(first, start, 96), bytes);
        assert_eq!(gpu.read_buffer(next, offset, 64), bytes[32..]);
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        println!("verified GPU readback through both address windows");
    }

    #[test]
    fn the_ordinary_frame_arena_overlap_crosses_an_address_seam() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        if space.mapper.twins.is_none() {
            return;
        }
        let seam = 4 * STEP;
        let address = seam - ROUND - GRANULE;
        let len = 2 * ROUND;
        // The rounded prefix ends a tile before the window seam. The ordinary overlap
        // continues two tiles into the next window, before the GPU copy begins.
        let read = ROUND + 3 * GRANULE + 16;
        let cpu = space.arena(address, len, GRANULE, read).expect("the frame arena");
        assert_eq!(space.counts.over_seams.load(Relaxed), 7);
        assert!(space.backed_in_window(address, len));
        let bytes = bytes_of(11, 64);
        let at = cpu + (seam - address) as usize - 32;
        // SAFETY: this test owns both tiles around the seam.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
        let (first, offset) = space.place(seam - 32).expect("the first window");
        let (second, next) = space.place(seam).expect("the following window");
        assert_eq!(gpu.read_buffer(first, offset, 64), bytes);
        assert_eq!(gpu.read_buffer(second, next, 32), bytes[32..]);

        let tail = seam + 2 * GRANULE;
        let at = cpu + (tail - address) as usize - 32;
        // SAFETY: this test owns the ordinary tile and the adjoining CPU-readable tail.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at as *mut u8, bytes.len()) };
        let (window, offset) = space.place(tail - 32).expect("the ordinary overlap and copied tail");
        assert_eq!(gpu.read_buffer(window, offset, 32), bytes[..32]);
        assert_eq!(gpu.read_buffer(window, offset + 32, 32), vec![0; 32]);
        // SAFETY: as above.
        assert!(unsafe { space.written_back(at, bytes.len()) });
        assert_eq!(gpu.read_buffer(window, offset, 64), bytes);
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        println!("verified non-ReBAR overlap on both sides of the window seam and the copied tail");
    }

    #[test]
    fn a_frame_arena_short_address_covers_the_whole_view() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let seam = 4 * STEP;
        let named = 216 << 17;
        let address = seam - named;
        let cpu = space.arena(address, 3649 * GRANULE, named, 128 << 20).expect("the frame arena");
        let arena = space.arena.get().expect("the published arena");
        assert_ne!(arena.short, 0);

        let at = seam - 16;
        let bytes = bytes_of(7, 32);
        let write_at = cpu + (at - address) as usize;
        // SAFETY: this test owns both tiles around the seam.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), write_at as *mut u8, bytes.len()) };
        // Both tiles are in the write-in-place prefix.
        assert!(!unsafe { space.written_back(write_at, bytes.len()) });
        let fast = arena.short + named - 16;
        assert_eq!(space.known_bytes(at, 16), Some((space.va(at), fast)));
        let (window, offset) = space.place(fast).expect("the prefix alias");
        assert_eq!(gpu.read_buffer(window, offset, 16), bytes[..16]);

        // Leave just one free tile, so a new alias cannot cover both tiles of the view.
        let (slot, slots) = {
            let mut backing = space.lock();
            let second = backing.second.as_mut().expect("short addresses");
            let slots = second.granules - second.free.tail - 1;
            (second.free.take(slots).expect("the temporary reservation"), slots)
        };
        let no_second = space.counts.no_second.load(Relaxed);
        assert_eq!(space.known_bytes(at, 32), Some((space.va(at), 0)));
        assert_eq!(space.counts.no_second.load(Relaxed), no_second + 1);
        let (window, offset) = space.place(at).expect("the wide view");
        assert_eq!(gpu.read_buffer(window, offset, 32), bytes);

        space.lock().second.as_mut().unwrap().free.give(slot, slots);
        let (va, short) = space.known_bytes(at, 32).expect("a view across the named prefix");
        assert_eq!(va, space.va(at));
        assert!(short != 0 && short != fast);
        let (window, offset) = space.place(short).expect("the full short alias");
        assert_eq!(gpu.read_buffer(window, offset, 32), bytes);
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        println!("verified prefix, wide-only fallback and full short alias with GPU readback");
    }

    #[test]
    fn the_arena_is_the_cards_memory_in_one_piece() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        // The engine's own: 216 pages of 128 KiB.
        let (address, len) = (0x2ff3_0000u64, 216u64 << 17);
        // (What is read back begins inside a tile.)
        let cpu = space.arena(address, len, 40 << 17, (100 << 17) + 5000).expect("the arena");
        for at in [address, address + GRANULE - 16, address + (41 << 17), address + len - 64] {
            assert_eq!(space.known_bytes(at, 64), Some((space.va(at), space.short(at, 64).unwrap())));
            assert_eq!(space.known_bytes(at + 4, 32), Some((space.va(at + 4), 0)));
        }
        assert_eq!(space.known_bytes(address, 0), Some((space.va(address), address)));
        // The arena, and the card's copy of what the processor reads too. (What was tried until two heaps lay in a row is gone.)
        // With `in_a_row_virtual` on ReBAR (`over == 0`), the ordinary tail is CPU-only `VirtualAlloc` memory rather than a D3D12 heap.
        let expected_heaps = if space.arena.get().is_some_and(|a| a._ordinary.is_some()) { len } else { len + (116 << 17) };
        assert_eq!(space.counts.heaps.load(Relaxed), expected_heaps);
        for (at, n) in [(address - 1, 1), (address + len - 16, 17), (0, 64), (u64::MAX - 31, 64)] {
            assert_eq!(space.known_bytes(at, n), None);
        }
        println!("{}", space.line());
        let bytes = bytes_of(77, 5_000_000);
        // SAFETY: inside the arena's mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (cpu + 8_000_000) as *mut u8, bytes.len()) };
        let (window, at) = space.place(address + 8_000_000).expect("a window");
        assert!(gpu.read_buffer(window, at, bytes.len() as u64) == bytes, "the card read something else");
        assert!(space.in_arena(address) && space.in_arena(address + len - 1) && !space.in_arena(address + len) && !space.in_arena(address - 1));
        assert_eq!((space.title_address(cpu as u64 + 8_000_000), space.title_address(cpu as u64 + len)), (address + 8_000_000, cpu as u64 + len));
        assert_eq!((space.title_address(address), space.pointer(address + 70_000)), (address, Some((cpu + 70_000) as *mut u8)));
        assert!(space.arena(address, len, len, len).is_err() && space.arena(address + 4, 100, 100, 100).is_err());
        // Over the seam to what the processor reads too: the card sees that part when the engine says so.
        const BEFORE: usize = 3000;
        let seam = address + (100 << 17) - BEFORE as u64;
        let own = cpu + (seam - address) as usize;
        // SAFETY: inside the arena's mapping.
        unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), own as *mut u8, 200_000) };
        let (window, at) = space.place(seam).expect("a window");
        let seen = gpu.read_buffer(window, at, 200_000);
        assert!(seen[..BEFORE] == bytes[..BEFORE] && seen[BEFORE..].iter().all(|b| *b == 0), "the card read something else before");
        // SAFETY: as above, and nobody writes there.
        assert!(unsafe { space.written_back(own, 200_000) } && !unsafe { space.written_back(cpu, 200_000) });
        assert!(gpu.read_buffer(window, at, 200_000) == bytes[..200_000], "the card read something else over the seam");
        // What is written for the engine there is seen at once.
        // SAFETY: memory of the test's.
        unsafe { space.write(seam + 50_000, bytes[7..].as_ptr(), 70_000) }.expect("written");
        assert!(gpu.read_buffer(window, at + 50_000, 70_000) == bytes[7..70_007], "the card read something else afterwards");
        // SAFETY: as above.
        assert!(unsafe { std::slice::from_raw_parts((own + 50_000) as *const u8, 70_000) } == &bytes[7..70_007], "the processor read something else");
        assert_eq!(space.arena.get().map(|b| b.on_card), Some(100 << 17), "the two heaps do not lie in a row");
        // All of it to be read, or nothing: one kind of memory.
        for read in [0, len] {
            let space = Space::new(&gpu.device).expect("the space");
            let cpu = space.arena(address, len, 1 << 17, read).expect("the arena");
            let last = cpu + len as usize - 4;
            // SAFETY: as above.
            assert_eq!(unsafe { (last as *mut u32).write(77); space.written_back(last, 4) }, read == 0);
            let (window, at) = space.place(address + len - 4).expect("a window");
            assert_eq!((gpu.read_buffer(window, at, 4), space.arena.get().map(|b| b.on_card)), (vec![77, 0, 0, 0], Some(read)));
        }
        // The same where the last tile is not full: all of it is the card's still.
        for len in [GRANULE + 1, 3 * GRANULE - 8] {
            let space = Space::new(&gpu.device).expect("the space");
            let cpu = space.arena(address, len, 1 << 16, len).expect("the arena");
            assert_eq!(space.arena.get().map(|b| b.on_card), Some(len.div_ceil(GRANULE) * GRANULE));
            // SAFETY: inside the arena's mapping, which is of whole tiles.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), cpu as *mut u8, len as usize) };
            let (window, at) = space.place(address).expect("a window");
            assert!(gpu.read_buffer(window, at, len) == bytes[..len as usize], "the card read something else");
        }
        // The engine's pools can end on any granule. The card sees what is over a round size at once, like the rest in front.
        for (len, read) in [((124 << 20) + GRANULE + (104 << 20), (124 << 20) + GRANULE), (228 << 20, (124 << 20) + 7 * GRANULE + 5000)] {
            let space = Space::new(&gpu.device).expect("the space");
            let cpu = space.arena(address, len, 40 << 17, read).expect("the arena");
            let exact_card = read / GRANULE * GRANULE;
            let expected_on_card = if space.arena.get().is_some_and(|a| a._ordinary.is_some()) { exact_card } else { 124 << 20 };
            assert_eq!(space.arena.get().map(|b| b.on_card), Some(expected_on_card), "the two heaps do not lie in a row");
            let (own, seam) = (cpu + expected_on_card as usize - BEFORE, address + expected_on_card - BEFORE as u64);
            // SAFETY: inside the arena's mapping.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), own as *mut u8, 200_000) };
            // SAFETY: as above, and nobody writes there.
            assert!(unsafe { space.written_back(own, 200_000) });
            let (window, at) = space.place(seam).expect("a window");
            assert!(gpu.read_buffer(window, at, 200_000) == bytes[..200_000], "the card read something else over the seam");
            // SAFETY: as above.
            unsafe { std::ptr::copy_nonoverlapping(bytes[9..].as_ptr(), own as *mut u8, 200_000) };
            let at_once = BEFORE + (exact_card - expected_on_card) as usize;
            let now = gpu.read_buffer(window, at, at_once.min(200_000) as u64);
            assert!(now == bytes[9..9 + now.len()], "the card waits for a word about what the processor only writes");
        }
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    #[test]
    fn an_address_and_a_view_reach_the_same_bytes() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let gib = 1u64 << 30;
        // SAFETY: a descriptor heap of our own, one shader-visible and one the clear reads; the buffers live to the end.
        unsafe {
            let heap = |flags| -> ID3D12DescriptorHeap {
                gpu.device
                    .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, NumDescriptors: 8, Flags: flags, NodeMask: 0 })
                    .expect("a heap")
            };
            let (seen, plain) = (heap(D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE), heap(D3D12_DESCRIPTOR_HEAP_FLAG_NONE));
            let size = gpu.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV);
            for (n, address) in [3 * gib + 256, 7 * gib + 256, 8 * gib - 4096, 127 * gib].into_iter().enumerate() {
                space.back(address, 8192).expect("backed");
                let (window, at) = space.place(address).expect("a window");
                let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                    Format: DXGI_FORMAT_R32_TYPELESS,
                    ViewDimension: D3D12_UAV_DIMENSION_BUFFER,
                    Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 {
                        Buffer: D3D12_BUFFER_UAV {
                            FirstElement: at / 4,
                            NumElements: 2048,
                            Flags: D3D12_BUFFER_UAV_FLAG_RAW,
                            ..Default::default()
                        },
                    },
                };
                let mut handle = plain.GetCPUDescriptorHandleForHeapStart();
                handle.ptr += n * size as usize;
                let mut shown = seen.GetCPUDescriptorHandleForHeapStart();
                shown.ptr += n * size as usize;
                gpu.device.CreateUnorderedAccessView(window, None, Some(&desc), handle);
                gpu.device.CreateUnorderedAccessView(window, None, Some(&desc), shown);
                let mut card = seen.GetGPUDescriptorHandleForHeapStart();
                card.ptr += n as u64 * u64::from(size);
                let value = 0xabcd_0000 + n as u32;
                gpu.run(|l| {
                    l.SetDescriptorHeaps(&[Some(seen.clone())]);
                    l.ClearUnorderedAccessViewUint(card, handle, window, &[value; 4], &[]);
                });
                let word = |at: u64| u32::from_le_bytes(on_card(&space, &gpu, at, 4).try_into().unwrap());
                assert_eq!((word(address), word(address + 2048)), (value, value), "a view at {address:#x}");
                gpu.run(|l| l.WriteBufferImmediate(1, &D3D12_WRITEBUFFERIMMEDIATE_PARAMETER { Dest: space.va(address), Value: !value }, None));
                assert_eq!(word(address), !value, "a write by address at {address:#x}");
            }
        }
    }

    /// Whatever comes first: the view, the memory, or other memory.
    #[test]
    fn texels_of_twelve_bytes_begin_on_any_four() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let gib = 1u64 << 30;
        // In the middle of a step, in its first granule, over a seam, high up: their windows begin on different remainders of 12.
        let all = [5 * gib + 0x1_2340, 6 * gib + 0x100, 8 * gib - GRANULE - 0x200, 3000 * gib + 0x77_7000];
        let len = 3 * GRANULE;
        let same = |n: usize, address: u64, bytes: &[u8]| {
            for more in [0, 4, 8] {
                let (buffer, at, room) = space.on_twelve(address + more, len - more).expect("a place");
                assert!(at % 12 == 0 && room >= len - more);
                let read = gpu.read_buffer(buffer, at, len - more);
                assert!(read == bytes[more as usize..], "buffer {n}, {more} bytes further on");
            }
        };
        for (n, &address) in all.iter().enumerate() {
            if n % 2 == 0 {
                // Looked at before it has memory: nothing, as a view of nothing shows.
                same(n, address, &vec![0; len as usize]);
            }
            space.hold(address, len).expect("held");
            let bytes = bytes_of(n + 70, len as u32);
            // SAFETY: our own vector.
            unsafe { space.write(address, bytes.as_ptr(), len) }.expect("written");
            same(n, address, &bytes);
        }
        // All of it goes, others take the tiles in another order, and the first come again.
        all.iter().for_each(|&a| space.let_go(a, len));
        (0..=FRAMES).for_each(|_| space.frame());
        space.hold(50 * gib, 5 * GRANULE).expect("held");
        for (n, &address) in all.iter().enumerate().rev() {
            assert!(!space.backed(address, 4));
            space.hold(address, len).expect("held");
            let bytes = bytes_of(n + 90, len as u32);
            // SAFETY: as above.
            unsafe { space.write(address, bytes.as_ptr(), len) }.expect("written");
            same(n, address, &bytes);
        }
        assert!(space.on_twelve(5 * gib + 2, 100).is_none() && space.on_twelve(SPAN, 12).is_none());
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        println!("{}", space.line());
    }

    #[test]
    fn mapping_costs_little_and_writing_is_fast() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let t = std::time::Instant::now();
        space.back(1 << 30, 256 << 20).expect("backed");
        let backed = t.elapsed();
        let from = vec![7u8; 64 << 20];
        let t = std::time::Instant::now();
        // SAFETY: our own vector.
        unsafe { space.write((1 << 30) + 4096, from.as_ptr(), from.len() as u64) }.expect("written");
        let s = t.elapsed();
        println!("256 MiB backed in {backed:?}; 64 MiB written in {s:?} ({:.1} GB/s)", from.len() as f64 / s.as_secs_f64() / 1e9);
    }

    /// Ordinary memory behind a window, between two pieces of the card's: both sides see each other's bytes, and the processor reads it at its
    /// own speed.
    #[test]
    fn ordinary_memory_lies_behind_a_window_too() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let size = 32u64 << 20;
        let own = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        };
        let heaps = [space.heap(size).expect("card"), space.heap_of(size, own, D3D12_HEAP_FLAG_NONE).expect("ordinary"), space.heap(size).expect("card")];
        let cpus = heaps.each_ref().map(|h| h.cpu);
        println!("the processor's addresses: {:x?}", cpus);
        let at = 5 * STEP;
        let mut b = space.lock();
        let tiles = (size / GRANULE) as u32;
        let first = b.heaps.len() as u32;
        b.heaps.extend(heaps.into_iter().map(Tiles::whole));
        let runs: Vec<Run> = (0..3).map(|n| Run { window: at / STEP, earlier: 0, to: n * tiles, heap: first + n, from: 0, tiles }).collect();
        space.map(&mut b, runs).expect("mapped");
        drop(b);
        let window = space.window(at / STEP).expect("a window").resource.clone();
        // What the processor writes at the seams the card reads through the window, and back.
        for n in 0..3u64 {
            let bytes = bytes_of(n as usize + 3, 4096);
            let to = (cpus[n as usize] + size as usize - 4096) as *mut u8;
            // SAFETY: the end of a mapped heap.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), to, 4096) };
            assert!(gpu.read_buffer(&window, (n + 1) * size - 4096, 4096) == bytes, "piece {n}");
            let turned: Vec<u8> = bytes.iter().map(|b| !b).collect();
            gpu.write_buffer(&window, (n + 1) * size - 4096, &turned);
            // SAFETY: as above.
            assert!(unsafe { std::slice::from_raw_parts(to, 4096) } == turned, "piece {n} back");
        }
        assert_eq!(gpu.complaints(), Vec::<String>::new());
        for (n, name) in ["the card's memory", "ordinary memory"].into_iter().enumerate() {
            let began = std::time::Instant::now();
            let mut sum = 0u64;
            for i in 0..4096usize {
                // SAFETY: inside the heap.
                sum += u64::from(unsafe { ((cpus[n] + i * 64) as *const u32).read_volatile() });
            }
            let read = began.elapsed().as_nanos() / 4096;
            let mut to = vec![0u8; 1 << 18];
            let began = std::time::Instant::now();
            // SAFETY: as above.
            unsafe { std::ptr::copy_nonoverlapping(cpus[n] as *const u8, to.as_mut_ptr(), to.len()) };
            println!("{name}: {read} ns a read, 256 KiB copied out of it in {} us ({})", began.elapsed().as_micros(), sum & 1);
        }
    }

    #[test]
    fn the_titles_own_memory_is_seen_from_both_sides() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        // A piece as the title's heaps are made of, and memory from somewhere else: a reservation with two committed runs in it.
        pieces::open_with(&gpu.device).expect("a device that opens memory");
        let piece = pieces::new(20 << 20, 0).expect("a piece") as u64;
        let runs = 0x11_0000_0000u64;
        // SAFETY: memory of our own at a low address, as the title's is.
        unsafe {
            assert!(!VirtualAlloc(Some(runs as *const _), 64 << 20, MEM_RESERVE, PAGE_READWRITE).is_null(), "the test's addresses are taken");
            for (from, len) in [(0u64, 20usize << 20), (24 << 20, 1 << 20)] {
                assert!(!VirtualAlloc(Some((runs + from) as *const _), len, MEM_COMMIT, PAGE_READWRITE | PAGE_WRITECOMBINE).is_null());
            }
        }
        for (n, at) in [piece, runs].into_iter().enumerate() {
            let space = Space::new(&gpu.device).expect("the space");
            let a = at + (3 << 20) + 100;
            let show = |address, len| space.show(address, len, Wants::Always("a test"));
            assert!(!space.is_shown(a) && show(a, 200_000).expect("shown") && space.backed(a, 200_000) && show(a + 8, 100).expect("shown"));
            // (A piece is opened as a whole, and of the other no more than the granules the bytes lie in. Shown are those, and no others.)
            let (more, end) = (space.is_shown(at + (4 << 20)), if n == 0 { 20 << 20 } else { (3 << 20) + 4 * GRANULE });
            assert_eq!((more, space.room(a), space.counts.by_address.load(Relaxed)), (false, at + end - a, n as u64));
            assert_eq!(space.known_bytes(a, 200_000), Some((space.va(a), 0)));
            assert_eq!(space.known_bytes(a, space.room(a) + 1), None);
            let bytes = bytes_of(n + 9, 200_000);
            // SAFETY: inside the committed run.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), a as *mut u8, bytes.len()) };
            let (buffer, place) = space.place(a).expect("a buffer");
            assert!(gpu.read_buffer(buffer, place, 200_000) == bytes, "the card read something else");
            let turned: Vec<u8> = bytes.iter().map(|b| !b).collect();
            gpu.write_buffer(buffer, place, &turned);
            // SAFETY: as above.
            assert!(unsafe { std::slice::from_raw_parts(a as *const u8, 200_000) } == turned, "the processor read something else");
            assert_eq!((space.pointer(a), space.va(a + 4) - space.va(a)), (Some(a as *mut u8), 4));
            for more in [0, 4, 8] {
                let far = a + 2 * GRANULE + more;
                let (buffer, place, room) = space.on_twelve(far, 4000).expect("a place for three floats");
                assert_eq!((place % 12, room), (0, space.room(far)));
                let from = (far - a) as usize;
                assert!(gpu.read_buffer(buffer, place, 4000) == turned[from..][..4000], "{more} bytes further on it is something else");
            }
            // Bytes over the end of what is shown: more is opened, if there is more. Behind the memory: nothing.
            let over = at + (3 << 20) + 4 * GRANULE - 1000;
            assert!(show(over, 5000).expect("shown") && space.backed(over, 5000) && space.backed(a, 200_000));
            assert!(show(at + (20 << 20) - 8, 100).is_err());
            assert_eq!(space.counts.shows.load(Relaxed), 1 + n as u64);
            assert!(space.shown[0].get().unwrap().first);
            if n == 1 {
                assert!(!space.shown[1].get().unwrap().first, "the run opened over the end overlaps the first");
            }
            // What has memory of the card keeps it.
            let card = 70u64 << 30;
            space.hold(card, 100).expect("held");
            assert_eq!(show(card, 100), Ok(false));
            assert_eq!(gpu.complaints(), Vec::<String>::new());
            println!("{}", space.line());
        }
        let space = Space::new(&gpu.device).expect("the space");
        let show = |address, len| space.show(address, len, Wants::Always("a test"));
        assert!(show(runs + (20 << 20) - 8, 100).is_err() && show(runs + (30 << 20), 4).is_err());
        assert!(show(runs + (24 << 20) + 64, 4096).expect("shown"));
        // A buffer with memory of the card in a piece, before the piece is opened: that comes to its place when the buffer has gone.
        let held = piece + 5 * GRANULE;
        space.hold(held, 100).expect("held");
        assert!(show(piece, 100).expect("shown") && !space.is_shown(held) && show(held, 8) == Ok(false));
        space.let_go(held, 100);
        (0..FRAMES + 1).for_each(|_| space.frame());
        assert!(!space.is_shown(held) && show(held, 8) == Ok(true) && space.is_shown(held));
        assert_eq!(space.counts.shows.load(Relaxed), 2, "a piece is opened once");
        drop(space);
        // SAFETY: our own allocation, no longer used.
        unsafe { VirtualFree(runs as *mut _, 0, MEM_RELEASE) }.expect("freed");
    }

    /// The engine writes a buffer's views before it says that it made it, so the title's memory can be shown where a buffer of the card's alone is
    /// about to lie. (It was shown for good, and 16 MiB around it: then the engine's largest buffers lay behind the bus, one after the other.)
    #[test]
    fn a_buffer_gets_the_cards_memory_where_nobody_needs_the_titles() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        pieces::open_with(&gpu.device).expect("a device that opens memory");
        let piece = pieces::new(16 << 20, 0).expect("a piece") as u64;
        let space = Space::new(&gpu.device).expect("the space");
        let at = |granule: u64| piece + granule * GRANULE;
        // The title's processor writes a granule.
        let fill = |granule: u64, seed: usize| {
            let bytes = bytes_of(seed, GRANULE as u32);
            // SAFETY: inside the piece.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), at(granule) as *mut u8, bytes.len()) };
            bytes
        };
        let card_reads = |address: u64, len: u64| {
            let (buffer, place) = space.place(address).expect("a place");
            gpu.read_buffer(buffer, place, len)
        };
        // A view of bytes nobody has said anything about: their granules are the title's memory, no others, and nobody insists.
        let (first, second) = (fill(2, 5), fill(3, 6));
        assert_eq!(space.show(at(2) + 100, GRANULE, Wants::Perhaps), Ok(true));
        assert_eq!([1, 2, 3, 4].map(|g| (space.is_shown(at(g)), space.may_go(at(g)))), [(false, false), (true, true), (true, true), (false, false)]);
        let (before, va) = (space.place(at(2)).map(|(buffer, place)| (buffer.clone(), place)).expect("a place"), space.va(at(2) + 100));
        // The buffer is announced. It has the card's memory now, somewhere else, with all that lay in those granules.
        assert_eq!(space.hold(at(2) + 100, 2 * GRANULE), Ok(true));
        assert!((2..=4).all(|g| !space.is_shown(at(g)) && !space.may_go(at(g))) && space.backed(at(2) + 100, 2 * GRANULE));
        assert_ne!(space.va(at(2) + 100), va);
        assert!(card_reads(at(2), GRANULE) == first && card_reads(at(3), GRANULE) == second);
        // (A list on its way reads on where it was told to.)
        assert!(gpu.read_buffer(&before.0, before.1, GRANULE) == first);
        assert_eq!((space.hold(at(3) + 8, 16), space.show(at(3), 8, Wants::Always("a test"))), (Ok(false), Ok(false)), "from now on it stays there");

        // Where a buffer lies that both use, one of the card's that reaches into the same 64 KiB is the title's memory too, and all of it.
        assert_eq!(space.show(at(9) + 40, 64, Wants::Buffer), Ok(true));
        assert_eq!((space.may_go(at(9)), space.hold(at(8) + 8, 2 * GRANULE)), (false, Ok(false)));
        assert!((8..=10).all(|g| space.is_shown(at(g))) && space.backed(at(8) + 8, 2 * GRANULE));
        let bytes = fill(10, 7);
        assert!(card_reads(at(8) + 8, 2 * GRANULE)[2 * GRANULE as usize - 8..] == bytes[..8], "both see it at once");
        // The one both use goes. The other has no other memory for that, nor has one that comes beside it; the next that comes alone has the card's.
        space.no_longer(at(9) + 40, 64);
        assert_eq!((space.may_go(at(9)), space.hold(at(9) + 4096, 64), space.is_shown(at(9))), (true, Ok(false), true));
        space.let_go(at(8) + 8, 2 * GRANULE);
        space.let_go(at(9) + 4096, 64);
        assert_eq!(space.hold(at(9) + 4096, 64), Ok(true));
        assert_eq!([8, 9, 10].map(|g| space.is_shown(at(g))), [true, false, true]);
        // A copy goes as far as one kind of memory does.
        assert_eq!([(7, 10), (8, 0), (9, 0), (10, 5)].map(|(g, off)| space.run(at(g) + off, 3 * GRANULE)), [GRANULE - 10, GRANULE, GRANULE, GRANULE - 5]);
        assert_eq!(space.run(at(8) + 5, 8), 8);

        // Two that both use in one granule: until the second has gone too. And what is for good is for good.
        (0..2).for_each(|n| assert_eq!(space.show(at(20) + n * 256, 64, Wants::Buffer), Ok(true)));
        space.no_longer(at(20), 64);
        assert!(!space.may_go(at(20)));
        space.no_longer(at(20) + 256, 64);
        assert!(space.may_go(at(20)));
        // (What an address alone names stays beside others ...)
        assert_eq!(space.show(at(20), 8, Wants::Always("a test")), Ok(true));
        space.no_longer(at(20), 8);
        assert_eq!((space.may_go(at(20)), space.hold(at(20) + 64, 8), space.is_shown(at(20))), (true, Ok(false), true));
        // (... but not under a buffer of the card's that lies over all of it, in every granule.)
        let named = fill(31, 9);
        assert_eq!(space.show(at(30) + 512, 3 * GRANULE, Wants::Always("a test")), Ok(true));
        assert_eq!(space.show(at(30) + 256, 64, Wants::Always("a test")), Ok(true));
        assert_eq!(space.hold(at(30) + 256, 3 * GRANULE + 256), Ok(true));
        assert!((30..=33).all(|g| !space.is_shown(at(g))) && card_reads(at(31), GRANULE) == named);
        assert_eq!(space.show(at(30) + 512, 8, Wants::Always("a test")), Ok(false));
        assert_eq!((space.show(at(40), 2 * GRANULE, Wants::Always("a test")), space.hold(at(40), GRANULE + 8)), (Ok(true), Ok(false)), "more was named");
        let c = &space.counts;
        assert_eq!([&c.instead, &c.with_others, &c.shows].map(|n| n.load(Relaxed)), [3 + 4, 3 + 1, 1], "{}", space.line());
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    /// Others are at work in the title's memory while it is opened for the card. (By its address it would lose some of what they write to the
    /// first bytes of its pages just then: a hundred and more of these counts for each block.)
    #[test]
    fn nothing_written_meanwhile_is_lost() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        use std::sync::atomic::Ordering::AcqRel;
        let Some(gpu) = Gpu::get() else { return };
        const BYTES: usize = 16 << 20;
        const PAGES: usize = BYTES / 4096;
        let space = Space::new(&gpu.device).expect("the space");
        pieces::open_with(&gpu.device).expect("a device that opens memory");
        for block in 0..6 {
            let at = pieces::new(BYTES, 0).expect("a piece");
            // SAFETY: the first word of each page of the piece, which only counts here.
            let counter = |n: usize| unsafe { &*((at + n % PAGES * 4096) as *const AtomicU64) };
            let stop = AtomicBool::new(false);
            let counted: u64 = std::thread::scope(|s| {
                let threads: Vec<_> = (0..12)
                    .map(|n| {
                        let (stop, counter) = (&stop, &counter);
                        s.spawn(move || {
                            let mut mine = 0;
                            while !stop.load(Relaxed) {
                                (mine..mine + 64).for_each(|m| _ = counter(n * 337 + m).fetch_add(1, AcqRel));
                                mine += 64;
                            }
                            mine as u64
                        })
                    })
                    .collect();
                std::thread::sleep(std::time::Duration::from_millis(3));
                assert_eq!(space.show(at as u64 + 100, 8, Wants::Always("a test")), Ok(true));
                std::thread::sleep(std::time::Duration::from_millis(3));
                stop.store(true, Relaxed);
                threads.into_iter().map(|t| t.join().unwrap()).sum()
            });
            let arrived: u64 = (0..PAGES).map(|n| counter(n).load(Relaxed)).sum();
            assert_eq!(counted, arrived, "block {block}: {} of {counted} counts are lost", counted - arrived);
        }
        assert_eq!(space.counts.by_address.load(Relaxed), 0);
    }

    /// What the card was shown goes with the program. (Windows keeps a section for good when a heap was opened by its handle, whatever is closed: the
    /// PC then had less memory after each start of the game, until its own next one.)
    #[test]
    fn nothing_stays_behind_when_the_program_ends() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        const ENDS: &str = "HUSTLER_TEST_ENDS";
        const BYTES: usize = 128 << 20;
        let Some(gpu) = Gpu::get() else { return };
        if std::env::var_os(ENDS).is_some() {
            pieces::open_with(&gpu.device).expect("a device that opens memory");
            let space = Space::new(&gpu.device).expect("the space");
            let at = pieces::new(BYTES, 0).expect("a piece") as u64;
            assert_eq!((space.show(at, 100, Wants::Always("a test")), space.room(at)), (Ok(true), BYTES as u64));
            // As the game does, with everything open.
            std::process::exit(7);
        }
        // How much memory Windows has promised to everybody.
        let promised = || {
            let mut all = PERFORMANCE_INFORMATION { cb: size_of::<PERFORMANCE_INFORMATION>() as u32, ..Default::default() };
            // SAFETY: a plain query into our own structure.
            unsafe { K32GetPerformanceInfo(&mut all, all.cb) }.expect("Windows' figures");
            all.CommitTotal * all.PageSize
        };
        let of_this = ["--exact", "render::space::tests::nothing_stays_behind_when_the_program_ends", "--test-threads=1"];
        // What is left of such a program after a while, in MiB: less than half of it, or what it was at last.
        let left_behind = || {
            let before = promised();
            let ended = std::process::Command::new(std::env::current_exe().unwrap()).args(of_this).env(ENDS, "1").output().unwrap();
            assert_eq!(ended.status.code(), Some(7), "{}", String::from_utf8_lossy(&ended.stdout));
            let left = || promised().saturating_sub(before) >> 20;
            // (Windows takes a moment.)
            let gone = (0..30).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                left() < BYTES >> 21
            });
            if gone { 0 } else { left() }
        };
        // Whatever stays behind does so every time. Somebody else who takes as much meanwhile (a compiler does) does not.
        let mut each = Vec::new();
        while each.len() < 6 && each.last() != Some(&0) {
            each.push(left_behind());
        }
        assert_eq!(each.last(), Some(&0), "of {} MiB so many stayed behind each time: {each:?}", BYTES >> 20);
    }

    #[test]
    fn short_ranges_choose_the_shortest_gap_after_the_tail_fills() {
        let mut free = ShortRanges::new(16);
        assert_eq!(free.take(16), Some(0));
        free.give(1, 4);
        free.give(7, 2);
        free.give(11, 2);
        assert_eq!(free.take(0), None);
        assert_eq!(free.take(1), Some(7));
        assert_eq!(free.take(1), Some(8));
        free.give(15, 1);
        assert_eq!(free.take(1), Some(15));
        assert_eq!(free.take(1), Some(11));
        assert_eq!(free.take(1), Some(12));
        assert_eq!(free.take(1), Some(1));
        // The old end marks must not join these neighbors through a live slot.
        free.give(0, 1);
        free.give(5, 11);
        assert_eq!(free.take(15), None);
        free.give(1, 1);
        assert_eq!(free.take(16), Some(0));
        assert_eq!(free.take(1), None);
    }

    #[test]
    fn short_ranges_join_and_split_without_moving_live_addresses() {
        let mut s = Second::new(0, 5);
        assert_eq!(s.name(9, 1), Some(0));
        assert_eq!(s.name(20, 1), Some(1));
        assert_eq!(s.name(30, 1), Some(2));
        assert_eq!(s.name(40, 2), Some(3));
        assert_eq!(s.free.take(1), None);
        assert_eq!(s.forget(30), 1);
        assert_eq!(s.forget(20), 1);
        assert_eq!(s.free.take(3), None);
        assert_eq!(s.free.take(2), Some(1));
        assert_eq!(s.forget(41), 2);
        assert_eq!(s.free.take(1), Some(3));
        assert_eq!(s.free.take(1), Some(4));
        assert_eq!(s.free.take(1), None);
        assert_eq!(s.of[&(9, 1)], 0);
    }

    #[test]
    fn short_ranges_fit_kept_copies_after_the_tail_runs_out() {
        let mut s = Second::new(0, 65);
        assert_eq!(s.permanent(1), Some(0));
        for g in 0..64 {
            assert!(s.name(g, 1).is_some());
        }
        for g in 0..64 {
            assert_eq!(s.forget(g), 1);
        }
        assert_eq!(s.permanent(64), Some(1));
        assert_eq!(s.free.take(1), None);
    }

    #[test]
    fn short_ranges_recover_all_space_after_repeated_passes() {
        let mut s = Second::new(0, 16);
        for _ in 0..256 {
            assert_eq!(s.name(10, 4), Some(0));
            assert_eq!(s.name(12, 1), Some(4));
            assert_eq!(s.name(20, 8), Some(5));
            assert_eq!(s.forget(12), 5);
            assert_eq!(s.forget(12), 0);
            assert!(!s.at.contains_key(&10));
            assert_eq!(s.free.take(6), None);
            assert_eq!(s.forget(22), 8);
            assert!(s.at.is_empty() && s.of.is_empty());
            assert_eq!(s.name(50, 16), Some(0));
            assert_eq!(s.free.take(1), None);
            assert_eq!(s.forget(50), 16);
        }
    }

    #[test]
    fn short_ranges_choose_the_smallest_fit_and_return_a_failed_reservation() {
        let mut s = Second::new(0, 10);
        assert_eq!(s.name(1, 4), Some(0));
        assert_eq!(s.name(5, 1), Some(4));
        assert_eq!(s.name(6, 2), Some(5));
        assert_eq!(s.name(8, 1), Some(7));
        assert_eq!(s.forget(1), 4);
        assert_eq!(s.forget(6), 2);
        let at = s.permanent(2).unwrap();
        assert_eq!(at, 5);
        // The heap failed while the backing lock was released. Both neighbors retired meanwhile.
        assert_eq!(s.forget(5), 1);
        assert_eq!(s.forget(8), 1);
        assert_eq!(s.permanent(6), None);
        s.free.give(at, 2);
        assert_eq!(s.permanent(10), Some(0));
        assert_eq!(s.permanent(1), None);
    }

    #[test]
    fn short_ranges_reject_oversized_requests_without_losing_room() {
        let mut s = Second::new(0, 16);
        assert_eq!(s.permanent(1), Some(0));
        assert_eq!(s.free.take(u32::MAX), None);
        assert_eq!(s.permanent(u64::MAX), None);
        assert_eq!(Second::new(0, 0).permanent(1), None);
        assert_eq!(s.free.take(0), None);
        assert_eq!(s.free.take(15), Some(1));
    }

    #[test]
    fn short_ranges_retire_only_aliases_covering_the_lost_granule() {
        let mut s = Second::new(0, 12);
        assert_eq!(s.name(10, 4), Some(0));
        assert_eq!(s.name(10, 2), Some(4));
        assert_eq!(s.name(11, 3), Some(6));
        assert_eq!(s.name(12, 1), Some(9));
        assert_eq!(s.name(13, 2), Some(10));
        let slots = |s: &Second, g| s.at[&g].iter().map(|a| a.slot).collect::<Vec<_>>();
        assert_eq!(slots(&s, 12), [2, 7, 9]);
        assert_eq!(s.forget(12), 8);
        assert_eq!(s.forget(12), 0);
        assert_eq!(slots(&s, 10), [4]);
        assert_eq!(slots(&s, 11), [5]);
        assert_eq!(slots(&s, 13), [10]);
        assert_eq!(s.of[&(10, 2)], 4);
        assert_eq!(s.of[&(13, 2)], 10);
        assert_eq!(s.name(10, 4), Some(0));
        assert_eq!(s.forget(10), 6);
        assert_eq!(s.forget(14), 2);
        assert!(s.of.is_empty() && s.at.is_empty());
        assert_eq!(s.permanent(12), Some(0));
    }

    #[test]
    fn short_ranges_cache_the_first_and_last_slots_without_using_zero() {
        let count = u32::from(u16::MAX);
        let mut s = Second::new(0, count);
        assert_eq!(Second::cached_slot(s.name(10, 1).unwrap()), 1);
        assert_eq!(s.permanent(u64::from(count - 2)), Some(1));
        let last = s.name(11, 1).unwrap();
        assert_eq!(Second::cached_slot(last), u16::MAX);
        assert_eq!(s.name(12, 1), None);
        assert_eq!(s.forget(11), 1);
        assert_eq!(s.name(12, 1), Some(last));
    }

    #[test]
    fn short_ranges_retire_at_the_end_of_the_largest_reservation() {
        let n = (SECOND[0] / GRANULE) as u32;
        let mut s = Second::new(0, n);
        let first = SPAN / GRANULE - u64::from(n);
        assert_eq!(s.name(first, n), Some(0));
        let last = SPAN / GRANULE - 1;
        assert_eq!(u32::from(s.at[&last][0].slot), n - 1);
        assert_eq!(s.forget(last), u64::from(n));
        assert!(s.of.is_empty() && s.at.is_empty());
        assert_eq!(s.permanent(u64::from(n)), Some(0));
    }

    #[test]
    fn fullest_heap_tile_packing_drains_sparse_heaps_and_spares_retiring_ones() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let space = Space::new(&gpu.device).expect("the space");
        let frames = |n: u64| (0..n).for_each(|_| space.frame());

        // Keep SPARE heaps busy so any extra empty heap can retire after KEPT frames.
        let pin = 50u64 << 30;
        space.hold(pin, SPARE as u64 * HEAP).expect("pinned spare baseline");

        // Allocate five extra heaps (ids SPARE..SPARE+5):
        // - heap_old_empty (SPARE): emptied at frame FRAMES (oldest retiring heap)
        // - heap_sparse (SPARE + 1): 1 tile live
        // - heap_mid (SPARE + 2): 10 tiles live
        // - heap_nearly_full (SPARE + 3): 14 tiles live
        // - heap_recent_empty (SPARE + 4): emptied later at frame 2 * FRAMES + 10
        let base = 10u64 << 30;
        for i in 0..5u64 {
            space.hold(base + i * HEAP, HEAP).expect("initial full heap");
        }
        let old_empty_id = SPARE as u32;
        let sparse_id = old_empty_id + 1;
        let mid_id = old_empty_id + 2;
        let nearly_full_id = old_empty_id + 3;
        let recent_empty_id = old_empty_id + 4;

        // Retire all 16 tiles of old_empty_id first, plus partial tiles of sparse/mid/nearly_full.
        space.let_go(base, HEAP);
        space.let_go(base + HEAP + GRANULE, (TILES as u64 - 1) * GRANULE);
        space.let_go(base + 2 * HEAP + 10 * GRANULE, (TILES as u64 - 10) * GRANULE);
        space.let_go(base + 3 * HEAP + 14 * GRANULE, (TILES as u64 - 14) * GRANULE);
        frames(FRAMES);

        // Retire recent_empty_id several frames later so old_empty_id is closer to KEPT retirement.
        frames(10);
        space.let_go(base + 4 * HEAP, HEAP);
        frames(FRAMES);

        {
            let b = space.lock();
            assert_eq!(b.heaps[old_empty_id as usize].used, 0);
            assert_eq!(b.heaps[sparse_id as usize].used, 1);
            assert_eq!(b.heaps[mid_id as usize].used, 10);
            assert_eq!(b.heaps[nearly_full_id as usize].used, 14);
            assert_eq!(b.heaps[recent_empty_id as usize].used, 0);
        }

        // Request 8 new granules: 2 must finish nearly_full_id (14 -> 16), and 6 must pack mid_id (10 -> 16).
        // Neither sparse_id (1 tile) nor either retiring empty heap may be touched.
        let pack_a = 20u64 << 30;
        space.hold(pack_a, 8 * GRANULE).expect("packed into fullest partial heaps");
        {
            let b = space.lock();
            assert_eq!(b.heaps[nearly_full_id as usize].used, TILES);
            assert_eq!(b.heaps[mid_id as usize].used, TILES);
            assert_eq!(b.heaps[sparse_id as usize].used, 1, "sparse heap stays untouched so it can drain");
            assert_eq!(b.heaps[old_empty_id as usize].used, 0, "older retiring heap stays untouched");
            assert_eq!(b.heaps[recent_empty_id as usize].used, 0, "newer retiring heap stays untouched");
        }

        // Let the last tile of sparse_id go so it drains cleanly to 0, then fill 16 more tiles:
        // all partial heaps are now 16/16 or 0/16, so fallback wakes the most-recently-emptied heap
        // (sparse_id) while leaving old_empty_id undisturbed to finish KEPT retirement.
        frames(5);
        space.let_go(base + HEAP, GRANULE);
        frames(FRAMES);
        assert_eq!(space.lock().heaps[sparse_id as usize].used, 0);

        let pack_b = 21u64 << 30;
        space.hold(pack_b, HEAP).expect("wakes most recently emptied heap");
        {
            let b = space.lock();
            assert_eq!(b.heaps[sparse_id as usize].used, TILES, "most recently emptied heap absorbed the burst");
            assert_eq!(b.heaps[old_empty_id as usize].used, 0, "oldest empty heap remained undisturbed");
            assert_eq!(b.heaps[recent_empty_id as usize].used, 0, "second oldest empty heap remained undisturbed");
        }

        // Release `pin` now so there are `SPARE + 2` empty heaps (`2` above `SPARE`), with `pin`'s
        // heaps queued behind `old_empty_id` and `recent_empty_id`.
        space.let_go(pin, SPARE as u64 * HEAP);
        frames(FRAMES);

        // Advance until old_empty_id reaches KEPT (before recent_empty_id does) and verify old_empty_id retires!
        let now = space.frames();
        let old_since = space.lock().empty.front().expect("old empty entry").0;
        frames((old_since + KEPT).saturating_sub(now));
        gpu.run(|_| {});
        frames(1);
        {
            let b = space.lock();
            assert!(b.heaps[old_empty_id as usize].heap.is_none(), "oldest empty heap retired on schedule");
            assert!(b.heaps[recent_empty_id as usize].heap.is_some(), "younger empty heap has not reached KEPT yet");
        }
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    #[test]
    fn buffer_heaps_toggle_residency_priority_between_idle_and_active() {
        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        card::clear_priorities();
        let space = Space::new(&gpu.device).expect("the space");

        // Pre-allocate one dealt heap ahead of need: if it lives on the card it starts at LOW priority while empty.
        let ahead = space.pieces().expect("a dealt heap");
        let on_card = ahead.on_card;
        let raw_heap = ahead.heap.clone();
        space.deal(&mut space.lock(), ahead);
        if on_card {
            assert_eq!(card::heap_priority(&raw_heap).map(|(p, _)| p), Some(D3D12_RESIDENCY_PRIORITY_LOW));
        } else {
            assert_eq!(card::heap_priority(&raw_heap), None);
        }

        // Whole permanent heaps (`near`) stay at HIGH priority.
        let near = space.near(GRANULE).expect("permanent near copy");
        // (Without Resizable BAR the processor's own heaps are not on the card.)
        let (whole_heap, whole_on_card) = {
            let b = space.lock();
            let h = b.heaps[1].there();
            (h.heap.clone(), h.on_card)
        };
        if whole_on_card {
            assert_eq!(card::heap_priority(&whole_heap), Some((D3D12_RESIDENCY_PRIORITY_HIGH, 1)));
        }
        let _ = near;

        // 0 -> 1 raises the dealt heap to HIGH; 1 -> 2 makes no extra SetResidencyPriority call.
        let at = 4u64 << 30;
        space.hold(at, GRANULE).expect("first tile");
        let after_wake = card::heap_priority(&raw_heap);
        if on_card {
            assert_eq!(after_wake.map(|(p, _)| p), Some(D3D12_RESIDENCY_PRIORITY_HIGH));
        }
        space.hold(at + GRANULE, GRANULE).expect("second tile");
        assert_eq!(card::heap_priority(&raw_heap), after_wake);

        // 2 -> 1 stays HIGH; 1 -> 0 lowers back to LOW; 0 -> 1 restores HIGH again.
        space.let_go(at, GRANULE);
        (0..FRAMES).for_each(|_| space.frame());
        assert_eq!(card::heap_priority(&raw_heap), after_wake);

        space.let_go(at + GRANULE, GRANULE);
        (0..FRAMES).for_each(|_| space.frame());
        if on_card {
            assert_eq!(card::heap_priority(&raw_heap).map(|(p, _)| p), Some(D3D12_RESIDENCY_PRIORITY_LOW));
        }

        space.hold(at + 2 * GRANULE, GRANULE).expect("woken again");
        if on_card {
            assert_eq!(card::heap_priority(&raw_heap).map(|(p, _)| p), Some(D3D12_RESIDENCY_PRIORITY_HIGH));
        }
        assert_eq!(gpu.complaints(), Vec::<String>::new());
    }

    #[test]
    fn second_gaps_are_clipped_and_aligned_inwards() {
        let floor = SECOND_FLOOR;
        assert_eq!(largest_second_gap([(0, floor + GRANULE + 1, MEM_FREE)]), (floor, GRANULE));
        assert_eq!(largest_second_gap([(SHORT - GRANULE - 1, SHORT + GRANULE, MEM_FREE)]), (SHORT - GRANULE, GRANULE));
        assert_eq!(largest_second_gap([(floor + 1, floor + 2 * GRANULE - 1, MEM_FREE)]), (0, 0));
        assert_eq!(largest_second_gap([(SHORT, u64::MAX, MEM_FREE)]), (0, 0));
    }

    #[test]
    fn second_uses_the_largest_free_gap_without_combining_fragments() {
        let regions = [
            (64 << 20, 112 << 20, MEM_FREE),
            (112 << 20, 256 << 20, MEM_RESERVE),
            (256 << 20, 328 << 20, MEM_FREE),
            (328 << 20, 512 << 20, MEM_COMMIT),
            (512 << 20, 576 << 20, MEM_FREE),
        ];
        assert_eq!(largest_second_gap(regions), (256 << 20, MIN_SECOND));
        assert_eq!(largest_second_gap([(SECOND_FLOOR + 1, SECOND_FLOOR + MIN_SECOND, MEM_FREE)]).1, MIN_SECOND - GRANULE);
    }

    #[test]
    fn smallest_second_has_room_for_both_startup_allocations() {
        // These sizes are private to start and views.
        const TABLES: u64 = 64 << 20;
        const COPIES: u64 = 8 << 20;
        const { assert!(MIN_SECOND >= TABLES + COPIES) };
        assert_eq!(SECOND.last(), Some(&MIN_SECOND));
        let mut smallest = Second::new(0, (MIN_SECOND / GRANULE) as u32);
        assert_eq!(smallest.permanent(TABLES / GRANULE), Some(0));
        assert_eq!(smallest.permanent(COPIES / GRANULE), Some((TABLES / GRANULE) as u32));
    }

    #[test]
    fn second_reserves_whole_granules_below_short() {
        let reserved = second().expect("a low address reservation");
        let bytes = u64::from(reserved.granules) * GRANULE;
        assert!(bytes >= MIN_SECOND);
        assert_eq!(reserved.from % GRANULE, 0);
        assert!(reserved.from >= SECOND_FLOOR && reserved.from + bytes <= SHORT);
    }
}
