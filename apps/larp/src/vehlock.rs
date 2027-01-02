//! Re-entrant serialization for the vehicle buffer pool detours.
//! Only the outermost call on a thread acquires the platform lock.

use std::cell::Cell;
#[cfg(windows)]
use std::cell::UnsafeCell;
use std::sync::OnceLock;

// The Windows SRWLOCK has one pointer-sized field. SRWLOCK_INIT is zero.
#[cfg(windows)]
#[repr(C)]
struct SrwLock(*mut std::ffi::c_void);

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn AcquireSRWLockExclusive(lock: *mut SrwLock);
    fn ReleaseSRWLockExclusive(lock: *mut SrwLock);
}

#[cfg(windows)]
struct PoolLock(UnsafeCell<SrwLock>);

// SAFETY: only the thread-safe SRW functions access the shared lock.
#[cfg(windows)]
unsafe impl Sync for PoolLock {}

#[cfg(windows)]
static POOL: PoolLock = PoolLock(UnsafeCell::new(SrwLock(std::ptr::null_mut())));

#[cfg(not(windows))]
static POOL: std::sync::Mutex<()> = std::sync::Mutex::new(());

thread_local! {
    static DEPTH: Cell<u32> = const { Cell::new(0) };
}

fn enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = super::vehfree::on(std::env::var("LARP_VEH_LOCK").ok().as_deref(), true);
        tracing::info!(on, "vehicle pool detour serialization (LARP_VEH_LOCK)");
        on
    })
}

pub(super) fn held<R>(f: impl FnOnce() -> R) -> R {
    if !enabled() {
        return f();
    }
    let _held = Held::take();
    f()
}

struct Held {
    #[cfg(windows)]
    outer: bool,
    #[cfg(not(windows))]
    _guard: Option<std::sync::MutexGuard<'static, ()>>,
}

impl Held {
    fn take() -> Self {
        let outer = DEPTH.with(|d| {
            let depth = d.get();
            d.set(depth + 1);
            depth == 0
        });
        #[cfg(windows)]
        if outer {
            // SAFETY: the static lock, taken once by this thread (its depth was 0).
            unsafe { AcquireSRWLockExclusive(POOL.0.get()) };
        }
        Held {
            #[cfg(windows)]
            outer,
            #[cfg(not(windows))]
            _guard: outer.then(|| {
                POOL.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }),
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get() - 1));
        #[cfg(windows)]
        if self.outer {
            // SAFETY: taken by this thread in `take`.
            unsafe { ReleaseSRWLockExclusive(POOL.0.get()) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

    #[test]
    fn a_thread_takes_the_lock_again_inside_itself() {
        let got = held(|| held(|| held(|| 7)));
        assert_eq!(got, 7);
        assert_eq!(DEPTH.with(Cell::get), 0);
    }

    #[test]
    fn detours_on_different_threads_never_overlap() {
        let inside = Arc::new(AtomicBool::new(false));
        let overlaps = Arc::new(AtomicU32::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let inside = inside.clone();
                let overlaps = overlaps.clone();
                std::thread::spawn(move || {
                    for _ in 0..500 {
                        held(|| {
                            if inside.swap(true, Ordering::SeqCst) {
                                overlaps.fetch_add(1, Ordering::SeqCst);
                            }
                            held(std::hint::spin_loop);
                            inside.store(false, Ordering::SeqCst);
                        });
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(overlaps.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_panic_inside_gives_the_lock_back() {
        let caught = std::panic::catch_unwind(|| held(|| panic!("inside")));
        assert!(caught.is_err());
        assert_eq!(DEPTH.with(Cell::get), 0);
        let other = std::thread::spawn(|| held(|| 1)).join().unwrap();
        assert_eq!(other, 1);
    }
}
