//! A view's finish job ends although the frame's instance map misses one of its objects.
//!
//! Once a view is known, a worker fills the instance lists of what is seen of it (`frameheap_view_finish_fill_items`). For each object of the view's
//! list it asks the frame's instance map, and it asks without an end: its probe goes on to the next group until it finds the key. An object the map does
//! not hold keeps the worker turning for ever, the recording jobs wait for the view, and after half a minute the engine's watchdog ends the game.
//!
//! So the map is asked before, for every object and as the job asks it, but with an end. Objects it does not hold are left out of the list the job reads:
//! they are not drawn in this view in this frame. Where all are held, which is nearly always, the list stays the engine's own.
//!
//! Ported from the other renderer (`apps/larp/src/heap_events.rs`, `without_unheld`).
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::*};

use larp_game::hooks::{Hooks, ViewItems};

/// Far more than a view has: against a wrong offset.
const MOST: usize = 1 << 16;
/// The key of an entry without an object.
const NO_OBJECT: u32 = 0x1FFFF;
const EMPTY: u8 = 0x80;

static ORIGINAL: AtomicUsize = AtomicUsize::new(0);
static PLACES: OnceLock<(&'static ViewItems, usize)> = OnceLock::new();
static LEFT_OUT: AtomicU64 = AtomicU64::new(0);

type Finish = extern "system" fn(usize) -> u64;

/// # Safety
/// `at` is readable for a `T`.
unsafe fn load<T: Copy>(at: usize) -> T {
    // SAFETY: by contract.
    unsafe { (at as *const T).read_unaligned() }
}

/// One of the engine's globals, which other threads may write meanwhile.
///
/// # Safety
/// `at` is readable for a `T`, and aligned for it.
unsafe fn global<T: Copy>(at: usize) -> T {
    // SAFETY: by contract.
    unsafe { (at as *const T).read_volatile() }
}

/// An object's key in the map, as the job makes it. `None`: its pool is not there. (The job would not turn then, but fault.)
///
/// # Safety
/// `object` is nought or an object of a view's list, in the image at `image`.
unsafe fn key_of(v: &ViewItems, image: usize, object: usize) -> Option<u32> {
    if object == 0 {
        return Some(NO_OBJECT);
    }
    // SAFETY (all of it): by contract; a pool's description is read only if there is one.
    unsafe {
        let pool = u32::from(load::<u8>(object + v.pool_at)) & 0x1F;
        let about: usize = global(image + v.pools + size_of::<u64>() * pool as usize);
        if about == 0 {
            return None;
        }
        let first: usize = load(about);
        let stride = load::<u32>(about + v.pool_stride_at) as usize;
        let generations: usize = load(about + v.pool_generations_at);
        if stride == 0 || generations == 0 || object < first {
            return None;
        }
        let index = ((object - first) / stride) as u32 & 0x1_FFFF;
        let generation: u32 = load(generations + size_of::<u32>() * index as usize);
        Some(index | pool << 17 | (generation << 5) & 0xFFC0_0000)
    }
}

/// Where a key's search begins: the group (not yet cut to the map's size), and the mark of its slot.
fn place(key: u32) -> (u32, u8) {
    let mut h = key ^ key >> 16;
    h = h.wrapping_mul(0x85EB_CA6B);
    h ^= h >> 13;
    h = h.wrapping_mul(0xC2B2_AE35);
    h ^= h >> 16;
    (h >> 7, (h & 0x7F) as u8)
}

/// Whether the map has the key. A group with a free slot ends the search, as where keys are put in.
///
/// # Safety
/// The map is the engine's, in the image at `image`.
unsafe fn holds(v: &ViewItems, image: usize, key: u32) -> bool {
    // SAFETY (all of it): by contract; only groups there are.
    unsafe {
        let count = global::<u32>(image + v.map);
        let groups: usize = global(image + v.map + size_of::<u64>());
        if groups == 0 || !count.is_power_of_two() {
            return false;
        }
        let (from, mark) = place(key);
        for k in 0..count {
            let group = groups + v.map_group * (from.wrapping_add(k) & (count - 1)) as usize;
            let marks: [u8; 16] = load(group);
            if (0..16).any(|i| marks[i] == mark && load::<u32>(group + 16 + 8 * i) == key) {
                return true;
            }
            if marks.contains(&EMPTY) {
                return false;
            }
        }
        false
    }
}

/// Calls the engine's job for a view, with a list of what the map holds.
///
/// # Safety
/// `view` is what the engine gives its job, at the job's beginning.
unsafe fn finish(v: &ViewItems, image: usize, view: usize, job: impl FnOnce(usize) -> u64) -> u64 {
    if view == 0 || v.map == 0 {
        return job(view);
    }
    // SAFETY (all of it): by contract. The view's list is its job's alone while that runs; entries, objects and entities are read as the job reads them,
    // and the engine's list is back in its place before anybody else looks.
    unsafe {
        let number = load::<i32>(view + v.view_at);
        if number < 0 {
            return job(view);
        }
        let list = image + v.lists + v.list_stride * number as usize;
        let (count_at, entries_at) = ((list + v.count_at) as *mut u32, (list + v.entries_at) as *mut usize);
        let (count, entries) = (count_at.read_volatile(), entries_at.read_volatile());
        if entries == 0 || count == 0 || count as usize > MOST {
            return job(view);
        }
        let missing = |k: usize| {
            let entry = entries + v.entry * k;
            let entity: usize = load(entry + v.entry_entity_at);
            // (The job passes it over.)
            if entity != 0 && load::<u8>(entity + v.skip_at) & v.skip_bit != 0 {
                return None;
            }
            let object: usize = load(entry + v.entry_object_at);
            key_of(v, image, object).filter(|&key| !holds(v, image, key)).map(|key| (object, key))
        };
        let Some(first) = (0..count as usize).find(|&k| missing(k).is_some()) else {
            return job(view);
        };
        let words = v.entry / size_of::<u64>();
        let mut kept: Vec<u64> = Vec::with_capacity(count as usize * words);
        let mut left = 0;
        for k in 0..count as usize {
            if k >= first && let Some((object, key)) = missing(k) {
                left += 1;
                let n = LEFT_OUT.fetch_add(1, Relaxed) + 1;
                if n <= 16 || n.is_power_of_two() {
                    tracing::warn!(
                        "the engine: the frame's instance map has not got object {object:#x} (key {key:#010x}), entry {k} of view {number}'s {count}: left out \
                         of the view, which would never have been finished; {n} so far"
                    );
                }
                continue;
            }
            kept.extend_from_slice(std::slice::from_raw_parts((entries + v.entry * k) as *const u64, words));
        }
        entries_at.write_volatile(kept.as_ptr() as usize);
        count_at.write_volatile(count - left);
        let answer = job(view);
        entries_at.write_volatile(entries);
        count_at.write_volatile(count);
        answer
    }
}

extern "system" fn finished(view: usize) -> u64 {
    // SAFETY: the function this stands before, with its signature.
    let original = unsafe { std::mem::transmute::<usize, Finish>(ORIGINAL.load(Relaxed)) };
    match PLACES.get() {
        // SAFETY: called by the engine in place of its job.
        Some(&(v, image)) => unsafe { finish(v, image, view, |view| original(view)) },
        None => original(view),
    }
}

/// # Safety
/// See [`super::install`].
pub(super) unsafe fn install(base: usize, hooks: &'static Hooks) -> Result<(), String> {
    let events = super::known(hooks.heap_events.as_ref(), "a view's finish job")?;
    let _ = PLACES.set((&events.view_items, base));
    // SAFETY: by contract; the bytes are compared, and ours has the function's signature.
    unsafe { super::before(base, &events.view_finish, finished as *const () as usize, &ORIGINAL, "a view's finish job")? };
    tracing::info!("the engine: a view is finished although the frame's instance map misses an object of it");
    Ok(())
}

#[cfg(test)]
#[path = "view_lists_tests.rs"]
mod tests;
