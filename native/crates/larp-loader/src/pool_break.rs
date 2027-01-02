//! The title's stop in Series X 1.0.2.1 for a frame pool with no room, when the pool was
//! only asked too early. At the start a thread can allocate from a frame pool (`+0x31ee0`)
//! before the title's set-up (`+0xcc8570`) has written the pool's state word at
//! `+0x77ae340`. The function then reads 0 and runs into `int3` at `+0x31f50`. Here the
//! thread waits for the word and goes on behind the read with it in `r14`. A pool that
//! was set up and is full stays the title's own matter.
//!
//! Ported from `paales/Darner` (`94172d25ee`, trustno1-coder, GPL-3.0-or-later) by Sanjxz
//! for the other renderer (`crates/larp-loader/src/crash.rs`, `pool_goes_on`).

use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::EXCEPTION_BREAKPOINT;
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD};

use crate::crash::diagnostic_bytes;

const TITLE_HASH: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
/// The break and the code behind it.
const BREAK: (usize, [u8; 5]) = (0x31f50, [0xcc, 0x48, 0x89, 0xe9, 0xe8]);
/// Where the function reads a pool's state.
const STATE_READ: (usize, [u8; 11]) = (
    0x31ee0,
    [0x48, 0x8d, 0x05, 0x59, 0xc4, 0x77, 0x07, 0x4e, 0x8b, 0x34, 0xe0],
);
/// Where it goes on with the state in `r14`: behind the read and the test of its flag,
/// which was set on the way to the break.
const GOES_ON: usize = 0x31ef4;
/// The states of the six pools.
const STATES: usize = 0x77a_e340;
const POOLS: u64 = 6;
const WAIT: Duration = Duration::from_secs(10);

static BASE: AtomicUsize = AtomicUsize::new(0);

/// Has threads wait at the break in one mapped Series X 1.0.2.1 image. Call before running
/// title code, with the original title hash and mapped base.
pub fn wait_for_frame_pools(hash: &str, base: usize) -> bool {
    let known = hash == TITLE_HASH && base != 0 && is_the_function(base);
    BASE.store(if known { base } else { 0 }, Ordering::Relaxed);
    known
}

fn is_the_function(base: usize) -> bool {
    diagnostic_bytes(base + BREAK.0) == Some(BREAK.1)
        && diagnostic_bytes(base + STATE_READ.0) == Some(STATE_READ.1)
}

/// The word once it is not 0, looked at every millisecond for at most `most`.
fn written(word: impl Fn() -> Option<u64>, most: Duration) -> Option<u64> {
    let begun = Instant::now();
    loop {
        match word()? {
            0 if begun.elapsed() < most => std::thread::sleep(Duration::from_millis(1)),
            0 => return None,
            state => return Some(state),
        }
    }
}

pub(crate) fn recover(fault: &EXCEPTION_RECORD, ctx: &mut CONTEXT) -> bool {
    recover_within(fault, ctx, WAIT)
}

fn recover_within(fault: &EXCEPTION_RECORD, ctx: &mut CONTEXT, most: Duration) -> bool {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0
        || fault.ExceptionCode != EXCEPTION_BREAKPOINT
        || fault.ExceptionAddress as usize != base + BREAK.0
        // r12 is the pool, r14 its state as the function read it. One that was there
        // is a pool with no room.
        || ctx.R14 != 0
        || ctx.R12 >= POOLS
        || !is_the_function(base)
    {
        return false;
    }
    let begun = Instant::now();
    let word = base + STATES + ctx.R12 as usize * 8;
    let Some(state) = written(|| diagnostic_bytes(word).map(u64::from_le_bytes), most) else {
        tracing::warn!(
            pool = ctx.R12,
            "the title asked a frame pool that was never set up, and it still is not: its stop stands"
        );
        return false;
    };
    static TOLD: AtomicU32 = AtomicU32::new(0);
    if TOLD.fetch_add(1, Ordering::Relaxed) < 8 {
        tracing::warn!(
            pool = ctx.R12,
            waited_ms = begun.elapsed().as_millis() as u64,
            "the title asked a frame pool before its set-up had written it: waited for the set-up, and the allocation goes on"
        );
    }
    (ctx.R14, ctx.Rip) = (state, (base + GOES_ON) as u64);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: u64 = 0x0040_0000_0000_0000;

    #[test]
    fn a_thread_goes_on_once_the_pool_is_set_up() {
        // An image that has nothing but the function's code and the pools' words.
        let mut image = vec![0u64; (STATES + 64) / 8];
        let base = image.as_mut_ptr() as usize;
        let put = |at: usize, bytes: &[u8]| {
            // SAFETY: within the image above, which outlives every use.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), (base + at) as *mut u8, bytes.len()) }
        };
        put(BREAK.0, &BREAK.1);
        put(STATE_READ.0, &STATE_READ.1);
        // SAFETY: a record and a context of zeros are ones.
        let (mut fault, mut ctx): (EXCEPTION_RECORD, CONTEXT) = unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        let at = base + BREAK.0;
        (fault.ExceptionCode, fault.ExceptionAddress) = (EXCEPTION_BREAKPOINT, at as *mut _);
        (ctx.Rip, ctx.R12) = (at as u64, 1);
        let short = Duration::from_millis(20);

        assert!(!recover_within(&fault, &mut ctx, short), "nothing is done before it is asked for");
        assert!(!wait_for_frame_pools("another build", base));
        assert!(!wait_for_frame_pools(TITLE_HASH, 0));
        assert!(wait_for_frame_pools(TITLE_HASH, base));

        // Never set up: the stop stands.
        assert!(!recover_within(&fault, &mut ctx, short));
        assert_eq!((ctx.Rip, ctx.R14), (at as u64, 0));

        // Set up while the thread waits.
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(short);
                put(STATES + 8, &FULL.to_le_bytes());
            });
            assert!(recover_within(&fault, &mut ctx, Duration::from_secs(10)));
        });
        assert_eq!((ctx.Rip, ctx.R14), ((base + GOES_ON) as u64, FULL));

        // A pool with no room, a pool there is not, another place and another exception stay what they are.
        ctx.Rip = at as u64;
        assert!(!recover_within(&fault, &mut ctx, short), "r14 has the state now");
        (ctx.R14, ctx.R12) = (0, POOLS);
        assert!(!recover_within(&fault, &mut ctx, short));
        ctx.R12 = 1;
        fault.ExceptionAddress = (at + 1) as *mut _;
        assert!(!recover_within(&fault, &mut ctx, short));
        fault.ExceptionAddress = at as *mut _;
        fault.ExceptionCode = windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION;
        assert!(!recover_within(&fault, &mut ctx, short));
        fault.ExceptionCode = EXCEPTION_BREAKPOINT;
        put(BREAK.0 + 1, &[0]);
        assert!(!recover_within(&fault, &mut ctx, short));
        assert_eq!(ctx.Rip, at as u64);
        assert!(!wait_for_frame_pools(TITLE_HASH, base));
    }

    #[test]
    fn the_break_and_the_place_it_goes_on_from_are_one_function() {
        assert_eq!(STATE_READ.0 + STATE_READ.1.len() + 9, GOES_ON);
        assert!(GOES_ON < BREAK.0 && BREAK.0 - GOES_ON < 0x80);
    }
}
