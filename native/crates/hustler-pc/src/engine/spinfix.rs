//! Bounded TTAS critical-section polling, PAUSE-backed Vyukov MPMC queue pop,
//! and DIV-free frame heap bump allocation (LARP_TTAS_SPINFIX, LARP_TTAS_SPIN_CAP).

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use larp_game::hooks::Function;

const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";

struct SpinFixes {
    critical_lock: Function,
    critical_slow_wait: usize,
    get_current_tid: usize,
    tls_tid_at: usize,
    mpmc_pop: Function,
    frameheap_alloc: Function,
    frameheap_align_table: usize,
    frameheap_bias: usize,
    frameheap_base: usize,
    frameheap_buffers: usize,
    frameheap_buffer_stride: usize,
    frameheap_state: usize,
}

const FIXES: SpinFixes = SpinFixes {
    // push r15, r14, rsi, rdi, rbp, rbx; sub rsp, 28h.
    critical_lock: Function {
        rva: 0x4B40,
        entry: &[
            0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xEC, 0x28,
        ],
        rip_relative: &[],
    },
    critical_slow_wait: 0xA7_C330,
    get_current_tid: 0x10D_65A0,
    tls_tid_at: 0x1454,
    // mov eax, [rcx+4]; mov r8d, eax; mov edx, eax.
    mpmc_pop: Function {
        rva: 0x4D9_DA60,
        entry: &[0x8B, 0x41, 0x04, 0x41, 0x89, 0xC0, 0x89, 0xC2],
        rip_relative: &[],
    },
    // push r15..rbx; sub rsp, 38h.
    frameheap_alloc: Function {
        rva: 0x3_1E30,
        entry: &[
            0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83,
            0xEC, 0x38,
        ],
        rip_relative: &[],
    },
    frameheap_align_table: 0x620_85C0,
    frameheap_bias: 0x77A_E2A0,
    frameheap_base: 0x77A_E310,
    frameheap_buffers: 0x77A_E1D0,
    frameheap_buffer_stride: 0x18,
    frameheap_state: 0x77A_E340,
};

const CS_FREE_OWNER: u64 = 0xFFFF_FFFF_0000_0000;
const MPMC_RING_MASK: u32 = 0x7FF;
const MPMC_RING_STRIDE: u32 = 0x800;

static SPIN_CLAIMED: AtomicBool = AtomicBool::new(false);
static IMAGE_BASE: AtomicUsize = AtomicUsize::new(0);
static FRAMEHEAP_ALLOC_ORIG: AtomicUsize = AtomicUsize::new(0);

fn ttas_spinfix_enabled() -> bool {
    let value = std::env::var("LARP_TTAS_SPINFIX").unwrap_or_default();
    !matches!(
        value.trim().to_ascii_lowercase().as_str(),
        "0" | "false" | "off" | "no"
    )
}

#[cfg(any(target_arch = "x86_64", test))]
fn classify_intel_long_pause(vendor_ebx_edx_ecx: [u32; 3], leaf1_eax: u32, leaf7_edx: u32) -> bool {
    if vendor_ebx_edx_ecx != [0x756e_6547, 0x4965_6e69, 0x6c65_746e] {
        return false;
    }
    if leaf7_edx & (1 << 15) != 0 {
        return true;
    }
    // Only base family 15 adds the extended family, so it can never become 6.
    if (leaf1_eax >> 8) & 0xf != 6 {
        return false;
    }
    let display_model = ((leaf1_eax >> 12) & 0xf0) | ((leaf1_eax >> 4) & 0xf);
    display_model >= 0x8C
        || matches!(
            display_model,
            0x4E | 0x55 | 0x5E | 0x6A | 0x6C | 0x7D | 0x7E | 0x8E | 0x9E | 0xA5 | 0xA6 | 0xA7
        )
}

#[cfg(target_arch = "x86_64")]
fn is_intel_long_pause_cpu() -> bool {
    use std::arch::x86_64::{__cpuid_count, CpuidResult};
    // Older toolchains declare this intrinsic unsafe.
    let cpuid: unsafe fn(u32, u32) -> CpuidResult = __cpuid_count;
    // SAFETY: x86-64 supports CPUID. Check the maximum basic leaf first.
    unsafe {
        let id = cpuid(0, 0);
        let signature = if id.eax >= 1 { cpuid(1, 0).eax } else { 0 };
        let features = if id.eax >= 7 { cpuid(7, 0).edx } else { 0 };
        classify_intel_long_pause([id.ebx, id.edx, id.ecx], signature, features)
    }
}

#[cfg(not(target_arch = "x86_64"))]
fn is_intel_long_pause_cpu() -> bool {
    false
}

#[inline]
fn resolve_cs_ttas_spin_cap(
    override_raw: Option<&str>,
    intel_long_pause: bool,
) -> (Option<u32>, u32) {
    let explicit = override_raw
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&v| v <= 16_384);
    let default = if intel_long_pause { 512 } else { 1024 };
    (explicit, default)
}

#[inline]
fn cs_ttas_spin_cap() -> (Option<u32>, u32) {
    static CAP: OnceLock<(Option<u32>, u32)> = OnceLock::new();
    *CAP.get_or_init(|| {
        resolve_cs_ttas_spin_cap(
            std::env::var("LARP_TTAS_SPIN_CAP").ok().as_deref(),
            is_intel_long_pause_cpu(),
        )
    })
}

#[cfg(all(target_arch = "x86_64", target_os = "windows"))]
#[inline]
fn current_tls_array() -> usize {
    let array: usize;
    // SAFETY: reads ThreadLocalStoragePointer from Win64 TEB `gs:[0x58]`.
    unsafe { std::arch::asm!("mov {}, gs:[0x58]", out(reg) array, options(nostack, readonly)) };
    array
}

#[cfg(not(all(target_arch = "x86_64", target_os = "windows")))]
#[inline]
fn current_tls_array() -> usize {
    0
}

#[cold]
#[inline(never)]
fn fetch_title_tid(slot: *mut u32, get_tid: extern "system" fn() -> u32) -> u32 {
    let tid = get_tid();
    if !slot.is_null() {
        // SAFETY: only this thread reads or writes its title TID cache.
        unsafe { slot.write(tid) };
    }
    tid
}

#[inline(always)]
fn resolve_title_tid(
    index: u32,
    array: impl FnOnce() -> usize,
    get_tid: extern "system" fn() -> u32,
) -> u32 {
    if index != u32::MAX {
        let tls = array();
        if tls != 0 {
            // SAFETY: the OS-assigned title TLS index selects this thread's block.
            let block = unsafe { *((tls as *const usize).add(index as usize)) };
            if block != 0 {
                let slot = (block + FIXES.tls_tid_at) as *mut u32;
                let cached = unsafe { slot.read() };
                if cached != u32::MAX {
                    return cached;
                }
                return fetch_title_tid(slot, get_tid);
            }
        }
    }
    fetch_title_tid(std::ptr::null_mut(), get_tid)
}

#[inline(always)]
fn try_cs(lock: usize, tid: u32) -> Result<(), u64> {
    // SAFETY: the guest token is aligned and only the owner writes depth.
    let owner = unsafe { &*(lock as *const AtomicU64) };
    let depth = (lock + 0x10) as *mut u32;
    let seen = owner.load(Ordering::Relaxed);
    if (seen >> 32) as u32 == tid {
        unsafe { depth.write(depth.read().wrapping_add(1)) };
        return Ok(());
    }
    if seen != CS_FREE_OWNER {
        return Err(seen);
    }
    owner.compare_exchange(
        CS_FREE_OWNER,
        ((tid as u64) << 32) | 1,
        Ordering::Acquire,
        Ordering::Relaxed,
    )?;
    unsafe { depth.write(1) };
    Ok(())
}

#[inline(always)]
fn acquire_critical_section_ttas(
    lock: usize,
    tid: u32,
    slow_wait: impl FnMut(usize, u32, u64) -> u64,
) {
    if let Err(observed) = try_cs(lock, tid) {
        contended(lock, tid, observed, slow_wait);
    }
}

#[cold]
#[inline(never)]
fn contended(
    lock: usize,
    tid: u32,
    mut observed: u64,
    mut slow_wait: impl FnMut(usize, u32, u64) -> u64,
) {
    let owner_word = unsafe { &*(lock as *const AtomicU64) };
    let recursion = (lock + 0x10) as *mut u32;
    let spin_cap = unsafe { *((lock + 0x1c) as *const u32) };
    let desired = ((tid as u64) << 32) | 1;
    let (cap, default_cap) = cs_ttas_spin_cap();
    let mut rem = spin_cap.min(cap.unwrap_or(default_cap));
    let mut backoff = 1u32;
    loop {
        if observed == CS_FREE_OWNER {
            match owner_word.compare_exchange(
                CS_FREE_OWNER,
                desired,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    // SAFETY: only the new owner writes the depth.
                    unsafe { recursion.write(1) };
                    return;
                }
                Err(cur) => observed = cur,
            }
        }
        if rem != 0 {
            for _ in 0..backoff {
                std::hint::spin_loop();
            }
            backoff = (backoff * 2).min(4);
            rem -= 1;
        } else if slow_wait(lock, tid, observed) as u8 != 0 {
            // The waiter acquired the lock. Only AL carries its result.
            return;
        }
        observed = owner_word.load(Ordering::Relaxed);
    }
}

extern "system" fn critical_lock_hook(lock: usize) {
    let base = IMAGE_BASE.load(Ordering::Acquire);
    // SAFETY: the verified image supplies both thunks with the title's ABI.
    let get_tid = unsafe {
        std::mem::transmute::<usize, extern "system" fn() -> u32>(base + FIXES.get_current_tid)
    };
    let index = larp_loader::title_tls_index().unwrap_or(u32::MAX);
    let tid = resolve_title_tid(index, current_tls_array, get_tid);
    acquire_critical_section_ttas(lock, tid, |lock, tid, observed| {
        let wait: extern "system" fn(usize, u32, u64) -> u64 =
            unsafe { std::mem::transmute(base + FIXES.critical_slow_wait) };
        wait(lock, tid, observed)
    });
}

/// Bounded 2048-slot Vyukov MPMC queue pop matching `0x4D9DA60`, adding `PAUSE` on contention retries.
#[inline]
extern "system" fn mpmc_pop_hook(queue: usize) -> u64 {
    // SAFETY: `queue` layout verified at `0x4D9DA60`.
    let dequeue_pos = unsafe { &*((queue + 0x04) as *const AtomicU32) };
    let seqs = (queue + 0x08) as *const AtomicU32;
    let items = (queue + 0x2008) as *const u64;

    let mut pos = dequeue_pos.load(Ordering::Relaxed);
    loop {
        let idx = (pos & MPMC_RING_MASK) as usize;
        // SAFETY: `idx < 2048`.
        let seq_cell = unsafe { &*seqs.add(idx) };
        let expected = pos.wrapping_add(1);
        let seq = seq_cell.load(Ordering::Acquire);
        let diff = seq.wrapping_sub(expected) as i32;
        if diff == 0 {
            match dequeue_pos.compare_exchange_weak(
                pos,
                expected,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    // SAFETY: slot `idx` is exclusively claimed by this consumer until `seq_cell` store.
                    let item = unsafe { *items.add(idx) };
                    seq_cell.store(pos.wrapping_add(MPMC_RING_STRIDE), Ordering::Release);
                    return item;
                }
                Err(new_pos) => {
                    std::hint::spin_loop();
                    pos = new_pos;
                }
            }
        } else if diff < 0 {
            return 0;
        } else {
            std::hint::spin_loop();
            pos = dequeue_pos.load(Ordering::Relaxed);
        }
    }
}

#[inline]
fn binary_gcd_u64(mut u: u64, mut v: u64) -> u64 {
    if u == 0 {
        return v;
    }
    if v == 0 {
        return u;
    }
    let shift = (u | v).trailing_zeros();
    u >>= u.trailing_zeros();
    loop {
        v >>= v.trailing_zeros();
        if u > v {
            std::mem::swap(&mut u, &mut v);
        }
        v -= u;
        if v == 0 {
            return u << shift;
        }
    }
}

// Rare nonstandard alignments still need the title's unsigned quotient and
// remainder. Remove one set bit of the quotient per step without a DIV.
fn div_rem_u64(mut value: u64, divisor: u64) -> (u64, u64) {
    debug_assert_ne!(divisor, 0);
    let mut quotient = 0;
    while value >= divisor {
        let mut shift = divisor.leading_zeros() - value.leading_zeros();
        if divisor << shift > value {
            shift -= 1;
        }
        value -= divisor << shift;
        quotient |= 1 << shift;
    }
    (quotient, value)
}

#[inline]
fn frameheap_lcm_exact(table_align: u64, caller_align: u64) -> Option<u64> {
    if table_align == 0 || caller_align == 0 {
        return None;
    }
    if table_align.is_power_of_two()
        && caller_align.is_power_of_two()
        && (table_align.trailing_zeros() + caller_align.trailing_zeros() < 64)
    {
        return Some(table_align.max(caller_align));
    }
    if table_align == 0x30 && caller_align.is_power_of_two() && caller_align <= (1u64 << 57) {
        return Some(if caller_align <= 16 {
            0x30
        } else {
            caller_align * 3
        });
    }
    let g = binary_gcd_u64(table_align, caller_align);
    // The title wraps the product before dividing, including on overflow.
    let product = table_align.wrapping_mul(caller_align);
    let lcm = if g.is_power_of_two() {
        product >> g.trailing_zeros()
    } else {
        div_rem_u64(product, g).0
    };
    (lcm != 0).then_some(lcm)
}

#[inline]
fn rem_fast_u64(x: u64, align: u64) -> u64 {
    if align.is_power_of_two() {
        return x & (align - 1);
    }
    // For 3 * 2^k keep the low k bits and reduce the upper bits modulo
    // the constant 3. This also covers 0x30, 0x60 and 0xC0.
    let shift = align.trailing_zeros();
    if align >> shift == 3 {
        return (((x >> shift) % 3) << shift) | (x & ((1 << shift) - 1));
    }
    div_rem_u64(x, align).1
}

#[inline]
fn frameheap_align_up_exact(off: u64, delta: u64, align: u64) -> u64 {
    let sum = delta.wrapping_add(off);
    if rem_fast_u64(sum, align) == 0 {
        off
    } else {
        let a = align.wrapping_add(sum).wrapping_sub(1);
        let b = align.wrapping_add(off).wrapping_sub(1);
        b.wrapping_sub(rem_fast_u64(a, align))
    }
}

#[inline]
fn frameheap_align_down_exact(off: u64, delta: u64, align: u64) -> u64 {
    let sum = delta.wrapping_add(off);
    off.wrapping_sub(rem_fast_u64(sum, align))
}

#[inline]
fn frameheap_bump_cas(
    state_slot: &AtomicU64,
    size32: u32,
    is_reverse: bool,
    delta: u64,
    lcm: u64,
) -> Option<u32> {
    let mut state = state_slot.load(Ordering::Relaxed);
    loop {
        // Both cursors live in one word. Match the title's signed comparisons
        // and sign extension when packing the low half of the new state.
        let low = state as u32;
        let high = (state >> 32) as u32;
        let (aligned, next) = if is_reverse {
            let top = high.wrapping_sub(size32) & !0x7f;
            let start = frameheap_align_down_exact(u64::from(top), delta, lcm) as u32;
            if (low as i32) > (start as i32) {
                return None;
            }
            (start, (low as i32 as u64) | (u64::from(start) << 32))
        } else {
            let start = frameheap_align_up_exact(u64::from(low), delta, lcm) as u32;
            let end = start.wrapping_add(size32);
            if (end as i32) > (high as i32) {
                return None;
            }
            (start, (end as i32 as u64) | (u64::from(high) << 32))
        };
        match state_slot.compare_exchange_weak(state, next, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return Some(aligned),
            Err(cur) => {
                std::hint::spin_loop();
                state = cur;
            }
        }
    }
}

#[cold]
#[inline(never)]
fn frameheap_fallback(size: u64, reverse: u64, class: u64, align: u64, heap: u64) -> u64 {
    let trampoline = FRAMEHEAP_ALLOC_ORIG.load(Ordering::Acquire);
    assert_ne!(trampoline, 0, "missing frameheap trampoline");
    // SAFETY: installed before title execution with the stock five-argument ABI.
    let original: extern "system" fn(u64, u64, u64, u64, u64) -> u64 =
        unsafe { std::mem::transmute(trampoline) };
    original(size, reverse, class, align, heap)
}

extern "system" fn frameheap_alloc_hook(
    size: u64,
    is_reverse: u64,
    class_idx: u64,
    caller_align: u64,
    heap_idx: u64,
) -> u64 {
    let base = IMAGE_BASE.load(Ordering::Acquire);
    let class = class_idx as u32 as usize;
    let heap = heap_idx as u32 as usize;
    // SAFETY: the title supplies valid class and heap indices. Only the
    // packed cursor pair is changed concurrently by bump allocations.
    let table_align = unsafe { *((base + FIXES.frameheap_align_table + class * 8) as *const u64) };
    let Some(lcm) = frameheap_lcm_exact(table_align, caller_align) else {
        return frameheap_fallback(size, is_reverse, class_idx, caller_align, heap_idx);
    };
    let (delta, heap_base, state_slot) = unsafe {
        let bias = *((base + FIXES.frameheap_bias + heap * 4) as *const u32);
        let heap_base = *((base + FIXES.frameheap_base + heap * 8) as *const u64);
        let buffer = base + FIXES.frameheap_buffers + heap * FIXES.frameheap_buffer_stride;
        let buf_base = *(buffer as *const u64);
        let state = &*((base + FIXES.frameheap_state + heap * 8) as *const AtomicU64);
        (
            u64::from(bias)
                .wrapping_add(heap_base)
                .wrapping_sub(buf_base),
            heap_base,
            state,
        )
    };
    match frameheap_bump_cas(state_slot, size as u32, is_reverse as u8 != 0, delta, lcm) {
        Some(offset) => heap_base.wrapping_add(u64::from(offset)),
        None => frameheap_fallback(size, is_reverse, class_idx, caller_align, heap_idx),
    }
}

/// # Safety
/// All three entries must be mapped and idle for the entire check and patch.
unsafe fn with_verified_entries(
    base: usize,
    fixes: &SpinFixes,
    patch: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    for (name, f) in [
        ("critical_lock", fixes.critical_lock),
        ("mpmc_pop", fixes.mpmc_pop),
        ("frameheap_alloc", fixes.frameheap_alloc),
    ] {
        // SAFETY: the installer runs before any title thread can enter these sites.
        let bytes =
            unsafe { std::slice::from_raw_parts((base + f.rva) as *const u8, f.entry.len()) };
        if bytes != f.entry {
            return Err(format!(
                "the engine: {name} signature mismatch at +{:#x}",
                f.rva
            ));
        }
    }
    patch()
}

// The signature check cannot predict a later relay or page-protection
// failure. Undo completed replacements in reverse order before returning.
fn patch_sites(
    mut apply: impl FnMut(Function, usize, bool) -> Result<(), larp_loader::DetourError>,
    mut restore: impl FnMut(Function) -> Result<(), larp_loader::DetourError>,
) -> Result<(), String> {
    let sites = [
        (
            FIXES.critical_lock,
            critical_lock_hook as *const () as usize,
            false,
        ),
        (FIXES.mpmc_pop, mpmc_pop_hook as *const () as usize, false),
        (
            FIXES.frameheap_alloc,
            frameheap_alloc_hook as *const () as usize,
            true,
        ),
    ];
    for (i, &(f, hook, detour)) in sites.iter().enumerate() {
        if let Err(error) = apply(f, hook, detour) {
            for &(prior, _, _) in sites[..i].iter().rev() {
                // Starting the title with an unrestored entry is unsafe.
                restore(prior).unwrap_or_else(|e| {
                    panic!("the engine: spin fix at +{:#x} failed ({error}), rollback at +{:#x} failed ({e})", f.rva, prior.rva)
                });
            }
            return Err(format!("the engine: spin fix at +{:#x}: {error}", f.rva));
        }
    }
    Ok(())
}

/// # Safety
/// The supported image is mapped at base and has not started executing.
unsafe fn install_sites(base: usize) -> Result<(), String> {
    if SPIN_CLAIMED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Ok(());
    }
    // SAFETY: the loader checks each signature again. No other code can
    // modify the entries between installation and a possible rollback.
    let result = unsafe {
        with_verified_entries(base, &FIXES, || {
            IMAGE_BASE.store(base, Ordering::Release);
            patch_sites(
                |f, hook, detour| {
                    if detour {
                        larp_loader::detour(
                            base + f.rva,
                            f.entry,
                            f.rip_relative,
                            hook,
                            &FRAMEHEAP_ALLOC_ORIG,
                        )
                    } else {
                        larp_loader::replace(base + f.rva, f.entry, hook)
                    }
                },
                |f| {
                    let at = base + f.rva;
                    let patched =
                        std::slice::from_raw_parts(at as *const u8, f.entry.len()).to_vec();
                    larp_loader::patch(at, &patched, f.entry)
                },
            )
        })
    };
    if result.is_err() {
        SPIN_CLAIMED.store(false, Ordering::Release);
    }
    result
}

/// # Safety
/// See the engine install contract. Native verifies the build before loading it.
pub(crate) unsafe fn install(base: usize) -> Result<(), String> {
    if !ttas_spinfix_enabled() || base == 0 {
        return Ok(());
    }
    if crate::title::BUILD != BUILD {
        return Err(format!("the engine: spin fixes require build {BUILD}"));
    }
    unsafe { install_sites(base) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lock_is_replaced_only_after_the_scene_and_the_input_compared_it() {
        let start = include_str!("../start.rs");
        let at = |text: &str| start.find(text).unwrap_or_else(|| panic!("{text}"));
        let replaced = at("engine::spinfix::install(");
        for earlier in ["engine::install(", "scene::install(", "hustler_input::install("] {
            assert!(at(earlier) < replaced, "{earlier}");
        }
    }

    #[test]
    fn intel_long_pause_and_spin_cap_overrides() {
        const INTEL: [u32; 3] = [0x756e_6547, 0x4965_6e69, 0x6c65_746e];
        const AMD: [u32; 3] = [0x6874_7541, 0x6974_6e65, 0x444d_4163];
        let default = |vendor, signature, flags| {
            resolve_cs_ttas_spin_cap(None, classify_intel_long_pause(vendor, signature, flags))
        };
        assert_eq!(default(AMD, 0x00A6_0F12, 0), (None, 1024));
        assert_eq!(default(AMD, 0x0009_06A3, 1 << 15), (None, 1024));
        assert_eq!(default(INTEL, 0x0003_06C3, 0), (None, 1024)); // Haswell
        assert_eq!(default(INTEL, 0x0009_0FA0, 0), (None, 1024));
        assert_eq!(default(INTEL, 0, 1 << 15), (None, 512));
        for model in [
            0x4E, 0x55, 0x5E, 0x6A, 0x6C, 0x7D, 0x7E, 0x8C, 0x8E, 0x97, 0x9A, 0x9E, 0xA5, 0xA6,
            0xA7, 0xB7, 0xBF,
        ] {
            let signature = ((model & 0xf0) << 12) | 0x600 | ((model & 15) << 4);
            assert_eq!(
                default(INTEL, signature, 0),
                (None, 512),
                "model {model:#x}"
            );
        }
        assert_eq!(
            resolve_cs_ttas_spin_cap(Some(" 256 "), false),
            (Some(256), 1024)
        );
        assert_eq!(
            resolve_cs_ttas_spin_cap(Some("1024"), true),
            (Some(1024), 512)
        );
        assert_eq!(resolve_cs_ttas_spin_cap(Some("0"), true), (Some(0), 512));
        assert_eq!(
            resolve_cs_ttas_spin_cap(Some("16384"), true),
            (Some(16384), 512)
        );
        for raw in ["16385", "-1", "bad", ""] {
            assert_eq!(resolve_cs_ttas_spin_cap(Some(raw), false), (None, 1024));
        }
    }

    #[test]
    fn missing_title_tls_uses_the_thread_id_thunk() {
        extern "system" fn get_tid() -> u32 {
            731
        }
        assert_eq!(resolve_title_tid(u32::MAX, || unreachable!(), get_tid), 731);
        assert_eq!(resolve_title_tid(1, || 0, get_tid), 731);
        const SLOT: usize = 0x1454 / 4;
        let mut block = [0u32; SLOT + 1];
        block[SLOT] = u32::MAX;
        let array = [0, block.as_mut_ptr() as usize];
        let read = |index| resolve_title_tid(index, || array.as_ptr() as usize, get_tid);
        assert_eq!(read(0), 731);
        assert_eq!(read(1), 731);
        assert_eq!(block[SLOT], 731);
        block[SLOT] = 99;
        assert_eq!(read(1), 99);
        assert_eq!(block[SLOT], 99);
    }

    #[repr(C, align(8))]
    struct MockCritSec {
        owner: AtomicU64,
        wait_sema: u64,
        recursion: u32,
        pad: [u32; 2],
        spin_cap: u32,
    }

    #[test]
    fn ttas_critical_section_recursion_and_slow_wait() {
        let mut cs = MockCritSec {
            owner: AtomicU64::new(CS_FREE_OWNER),
            wait_sema: 0,
            recursion: 0,
            pad: [0; 2],
            spin_cap: 16,
        };
        let addr = (&raw mut cs) as usize;
        acquire_critical_section_ttas(addr, 42, |_, _, _| unreachable!());
        assert_eq!(cs.owner.load(Ordering::Relaxed), (42u64 << 32) | 1);
        assert_eq!(cs.recursion, 1);
        acquire_critical_section_ttas(addr, 42, |_, _, _| unreachable!());
        assert_eq!(cs.recursion, 2);

        cs.owner.store((42u64 << 32) | 0x1234, Ordering::Relaxed);
        cs.recursion = u32::MAX;
        assert_eq!(try_cs(addr, 42), Ok(()));
        assert_eq!(cs.recursion, 0);
        assert_eq!(cs.owner.load(Ordering::Relaxed), (42u64 << 32) | 0x1234);

        let mut contended = MockCritSec {
            owner: AtomicU64::new((99u64 << 32) | 1),
            wait_sema: 0,
            recursion: 1,
            pad: [0; 2],
            spin_cap: 4,
        };
        let c_addr = (&raw mut contended) as usize;
        let mut slow_calls = 0u32;
        acquire_critical_section_ttas(c_addr, 77, |lock_ptr, tid, obs| {
            slow_calls += 1;
            assert_eq!(obs, (99u64 << 32) | 1);
            unsafe {
                (&*(lock_ptr as *const AtomicU64))
                    .store(((tid as u64) << 32) | 1, Ordering::Release);
                *((lock_ptr + 0x10) as *mut u32) = 1;
            }
            0x101
        });
        assert_eq!(slow_calls, 1);
        assert_eq!(contended.owner.load(Ordering::Relaxed), (77u64 << 32) | 1);
        contended.spin_cap = 0;
        acquire_critical_section_ttas(c_addr, 78, |_, _, _| {
            contended.owner.store(CS_FREE_OWNER, Ordering::Release);
            0x100
        });
        assert_eq!(contended.owner.load(Ordering::Relaxed), (78u64 << 32) | 1);
        assert_eq!(contended.recursion, 1);
    }

    #[test]
    fn frameheap_mixed_direction_race_and_relative_bias() {
        let slot = AtomicU64::new(8192u64 << 32);
        std::thread::scope(|scope| {
            for reverse in [true, false] {
                let slot = &slot;
                scope.spawn(move || {
                    for _ in 0..32 {
                        assert!(frameheap_bump_cas(slot, 128, reverse, 0, 128).is_some());
                    }
                });
            }
        });
        assert_eq!(slot.load(Ordering::Relaxed), (4096u64 << 32) | 4096);
        assert_eq!(frameheap_bump_cas(&slot, 1, false, 0, 1), None);
        slot.store(4096u64 << 32, Ordering::Relaxed);
        for reverse in [true, false] {
            let offset = frameheap_bump_cas(&slot, 17, reverse, 16, 48).unwrap();
            assert_eq!((offset + 16) % 48, 0);
        }
    }

    #[test]
    fn frameheap_lcm_and_bump_cas_match_exact() {
        assert_eq!(frameheap_lcm_exact(0x10, 0x100), Some(0x100));
        assert_eq!(frameheap_lcm_exact(0x30, 0x10), Some(0x30));
        assert_eq!(frameheap_lcm_exact(0x30, 0x20), Some(0x60));
        assert_eq!(frameheap_lcm_exact(0, 0x10), None);

        let slot = AtomicU64::new((4096u64 << 32) | 0x10);
        let off = frameheap_bump_cas(&slot, 0x40, false, 0, 0x100).unwrap();
        assert_eq!(off, 0x100);
        assert_eq!(slot.load(Ordering::Relaxed) as u32, 0x140);
        assert_eq!(frameheap_bump_cas(&slot, 8192, false, 0, 0x100), None);
    }

    #[test]
    fn mpmc_pop_wraps_both_position_and_sequence() {
        let mut q = vec![0u64; 0x6008 / 8];
        let ptr = q.as_mut_ptr() as usize;
        unsafe {
            ((ptr + 4) as *mut u32).write(u32::MAX);
            ((ptr + 8 + 2047 * 4) as *mut u32).write(0);
            ((ptr + 0x2008 + 2047 * 8) as *mut u64).write(17);
            ((ptr + 8) as *mut u32).write(1);
            ((ptr + 0x2008) as *mut u64).write(19);
            assert_eq!(mpmc_pop_hook(ptr), 17);
            assert_eq!(((ptr + 8 + 2047 * 4) as *const u32).read(), 2047);
            assert_eq!(mpmc_pop_hook(ptr), 19);
            assert_eq!(mpmc_pop_hook(ptr), 0);
        }
    }

    #[test]
    fn mpmc_concurrent_producers_and_consumers_recycle_every_slot() {
        const JOBS: usize = 8192;
        let mut q = vec![0u64; 0x6008 / 8];
        let ptr = q.as_mut_ptr() as usize;
        let seq = |i: usize| unsafe { &*((ptr + 8 + 4 * i) as *const AtomicU32) };
        for i in 0..2048 {
            seq(i).store(i as u32, Ordering::Relaxed);
        }
        let next = AtomicU32::new(0);
        let seen = (0..JOBS)
            .map(|_| AtomicBool::new(false))
            .collect::<Vec<_>>();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    for _ in 0..JOBS / 2 {
                        let pos = next.fetch_add(1, Ordering::Relaxed);
                        let i = (pos & MPMC_RING_MASK) as usize;
                        while seq(i).load(Ordering::Acquire) != pos {
                            assert!(std::time::Instant::now() < deadline);
                            std::thread::yield_now();
                        }
                        unsafe { ((ptr + 0x2008 + i * 8) as *mut u64).write(pos as u64 + 1) };
                        seq(i).store(pos + 1, Ordering::Release);
                    }
                });
                scope.spawn(|| {
                    for _ in 0..JOBS / 2 {
                        loop {
                            let job = mpmc_pop_hook(ptr);
                            if job != 0 {
                                assert!(!seen[job as usize - 1].swap(true, Ordering::Relaxed));
                                break;
                            }
                            assert!(std::time::Instant::now() < deadline);
                            std::thread::yield_now();
                        }
                    }
                });
            }
        });
        assert!(seen.iter().all(|s| s.load(Ordering::Relaxed)));
        for i in 0..2048 {
            assert_eq!(seq(i).load(Ordering::Acquire), (JOBS + i) as u32);
        }
        assert_eq!(mpmc_pop_hook(ptr), 0);
    }

    #[test]
    fn mpmc_pop_hook_drains_and_returns_zero_when_empty() {
        #[repr(C)]
        struct MockQueue {
            enqueue_pos: AtomicU32,
            dequeue_pos: AtomicU32,
            seqs: [AtomicU32; 2048],
            items: [u64; 2048],
        }
        let mut q = Box::new(MockQueue {
            enqueue_pos: AtomicU32::new(1),
            dequeue_pos: AtomicU32::new(0),
            seqs: std::array::from_fn(|i| AtomicU32::new(i as u32)),
            items: [0u64; 2048],
        });
        q.items[0] = 0xDEAD_BEEF;
        q.seqs[0].store(1, Ordering::Release);
        let ptr = (&raw mut *q) as usize;
        assert_eq!(mpmc_pop_hook(ptr), 0xDEAD_BEEF);
        assert_eq!(q.seqs[0].load(Ordering::Acquire), MPMC_RING_STRIDE);
        assert_eq!(mpmc_pop_hook(ptr), 0);
    }

    #[test]
    fn unusual_alignments_match_wrapping_title_arithmetic() {
        for a in [
            1u64,
            3,
            5,
            7,
            16,
            24,
            48,
            96,
            192,
            768,
            1 << 57,
            1 << 63,
            u64::MAX,
        ] {
            for b in [1, 3, 5, 16, 17, 48, 64, 0x100, 1 << 58, u64::MAX] {
                let (mut x, mut y) = (a, b);
                while y != 0 {
                    (x, y) = (y, x % y);
                }
                let expected = a.wrapping_mul(b) / x;
                assert_eq!(
                    frameheap_lcm_exact(a, b),
                    (expected != 0).then_some(expected)
                );
                for value in [0, b, b.wrapping_sub(1), b.wrapping_mul(a), u64::MAX] {
                    assert_eq!(rem_fast_u64(value, a), value % a);
                }
            }
        }
        assert_eq!(frameheap_lcm_exact(48, 0), None);
    }

    #[test]
    fn frameheap_fallback_forwards_all_five_arguments() {
        static CALLS: AtomicU32 = AtomicU32::new(0);
        static ARGS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
        extern "system" fn original(a: u64, b: u64, c: u64, d: u64, e: u64) -> u64 {
            for (out, arg) in ARGS.iter().zip([a, b, c, d, e]) {
                out.store(arg, Ordering::Relaxed);
            }
            CALLS.fetch_add(1, Ordering::Relaxed);
            0xaaaa_5555_3333_0000
        }
        // Only the class lookup is needed before the invalid alignment fallback.
        let table = [0u64];
        let base = table.as_ptr() as usize - FIXES.frameheap_align_table;
        IMAGE_BASE.store(base, Ordering::Release);
        FRAMEHEAP_ALLOC_ORIG.store(original as *const () as usize, Ordering::Release);
        let args = [(1 << 35) | 17, (2 << 35) | 1, 3 << 35, 4 << 35, 5 << 35];
        let [a, b, c, d, e] = args;
        let result = frameheap_alloc_hook(a, b, c, d, e);
        IMAGE_BASE.store(0, Ordering::Release);
        FRAMEHEAP_ALLOC_ORIG.store(0, Ordering::Release);
        assert_eq!(result, 0xaaaa_5555_3333_0000);
        assert_eq!(CALLS.load(Ordering::Relaxed), 1);
        assert_eq!(ARGS.each_ref().map(|v| v.load(Ordering::Relaxed)), args);
    }

    #[test]
    fn failed_detour_restores_both_replacements_in_reverse_order() {
        let mut patched = Vec::new();
        let mut restored = Vec::new();
        let result = patch_sites(
            |f, _, detour| {
                if detour {
                    assert_eq!(f.rva, FIXES.frameheap_alloc.rva);
                    return Err(larp_loader::DetourError::NoRoom(f.rva));
                }
                patched.push(f.rva);
                Ok(())
            },
            |f| {
                restored.push(f.rva);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(patched, [FIXES.critical_lock.rva, FIXES.mpmc_pop.rva]);
        assert_eq!(restored, [FIXES.mpmc_pop.rva, FIXES.critical_lock.rva]);
    }

    #[test]
    fn atomic_precheck_refuses_partial_install_when_any_entry_differs() {
        let mut fixes = FIXES;
        fixes.critical_lock.rva = 0;
        fixes.mpmc_pop.rva = 16;
        fixes.frameheap_alloc.rva = 32;
        let sites = [fixes.critical_lock, fixes.mpmc_pop, fixes.frameheap_alloc];
        let mut valid = [0u8; 48];
        for f in sites {
            valid[f.rva..f.rva + f.entry.len()].copy_from_slice(f.entry);
        }
        for mismatch in sites {
            let mut image = valid;
            image[mismatch.rva + mismatch.entry.len() - 1] ^= 1;
            let before = image;
            // SAFETY: all three compact entries are inside this isolated buffer.
            let result = unsafe {
                with_verified_entries(image.as_ptr() as usize, &fixes, || {
                    image.fill(0xcc);
                    Ok(())
                })
            };
            assert!(
                result
                    .unwrap_err()
                    .contains(&format!("+{:#x}", mismatch.rva))
            );
            assert_eq!(image, before);
        }
        let mut called = false;
        unsafe {
            with_verified_entries(valid.as_ptr() as usize, &fixes, || {
                called = true;
                Ok(())
            })
            .unwrap();
        }
        assert!(called);
    }
}
