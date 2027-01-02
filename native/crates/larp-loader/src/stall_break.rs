//! The title's stop in Series X 1.0.2.1 for streaming that is stuck, stepped over.
//! While its pool of streamed memory refuses in every frame, the title lets go of
//! what it can, one step after the other. When no step is left, three more times
//! nothing came of it and nothing it waits for arrives either, it runs
//! `int3; jmp short` to its normal return: a stop for a debugger only. Without one
//! it ends the process, though there may be memory again a moment later.
//! Ported from `paales/Darner` (`973d06ffa8`, trustno1-coder, GPL-3.0-or-later)
//! by Sanjxz for the other renderer (pull request 274, "frame-stall break").

use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::EXCEPTION_BREAKPOINT;
use windows_sys::Win32::System::Diagnostics::Debug::{CONTEXT, EXCEPTION_RECORD};

use crate::crash::diagnostic_bytes;

const TITLE_HASH: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";
const BREAK_RVA: usize = 0x2279daa;
/// `test bl, 1; je` to the normal return, the break, `jmp` to that return.
const CODE: [u8; 8] = [0xf6, 0xc3, 0x01, 0x74, 0x97, 0xcc, 0xeb, 0x94];
const BREAK_IN_CODE: usize = 5;

static BREAK_AT: AtomicUsize = AtomicUsize::new(0);
static STEPPED_OVER: AtomicUsize = AtomicUsize::new(0);

/// Has the break stepped over in one mapped Series X 1.0.2.1 image. Call before
/// running title code, with the original title hash and mapped base.
pub fn step_over_stall_break(hash: &str, base: usize) -> bool {
    let at = base
        .checked_add(BREAK_RVA)
        .filter(|&at| hash == TITLE_HASH && base != 0 && is_the_break(at));
    BREAK_AT.store(at.unwrap_or(0), Ordering::Relaxed);
    at.is_some()
}

fn is_the_break(at: usize) -> bool {
    diagnostic_bytes(at - BREAK_IN_CODE) == Some(CODE)
}

pub(crate) fn recover(fault: &EXCEPTION_RECORD, ctx: &mut CONTEXT) -> bool {
    let at = BREAK_AT.load(Ordering::Relaxed);
    if at == 0
        || fault.ExceptionCode != EXCEPTION_BREAKPOINT
        || fault.ExceptionAddress as usize != at
        || !is_the_break(at)
    {
        return false;
    }
    let times = STEPPED_OVER.fetch_add(1, Ordering::Relaxed) + 1;
    if times.is_power_of_two() {
        tracing::warn!(
            times,
            "the title stopped for a debugger, its streaming stuck for want of memory: stepped over, the game goes on"
        );
    }
    ctx.Rip = at as u64 + 1;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_known_break_is_stepped_over() {
        // An image that has nothing but the code around the break.
        let mut image = vec![0u8; BREAK_RVA + 16];
        image[BREAK_RVA - BREAK_IN_CODE..][..CODE.len()].copy_from_slice(&CODE);
        let base = image.as_ptr() as usize;
        let at = base + BREAK_RVA;
        // SAFETY: a record and a context of zeros are ones.
        let (mut fault, mut ctx): (EXCEPTION_RECORD, CONTEXT) =
            unsafe { (std::mem::zeroed(), std::mem::zeroed()) };
        (fault.ExceptionCode, fault.ExceptionAddress, ctx.Rip) =
            (EXCEPTION_BREAKPOINT, at as *mut _, at as u64);

        assert!(
            !recover(&fault, &mut ctx),
            "nothing is stepped over before it is asked for"
        );
        assert!(!step_over_stall_break("another build", base));
        assert!(!step_over_stall_break(TITLE_HASH, 0));
        assert!(!step_over_stall_break(TITLE_HASH, base + 1));
        assert!(!recover(&fault, &mut ctx));

        assert!(step_over_stall_break(TITLE_HASH, base));
        assert!(recover(&fault, &mut ctx));
        assert_eq!(
            ctx.Rip,
            at as u64 + 1,
            "it goes on with the jump behind the break"
        );

        // Another break, another exception at the same place, and other code there stay what they are.
        (fault.ExceptionAddress, ctx.Rip) = ((at + 1) as *mut _, at as u64 + 1);
        assert!(!recover(&fault, &mut ctx));
        (fault.ExceptionAddress, fault.ExceptionCode) = (
            at as *mut _,
            windows_sys::Win32::Foundation::EXCEPTION_ACCESS_VIOLATION,
        );
        assert!(!recover(&fault, &mut ctx));
        fault.ExceptionCode = EXCEPTION_BREAKPOINT;
        image[BREAK_RVA + 1] = 0xe8;
        assert!(!recover(&fault, &mut ctx));
        assert_eq!(ctx.Rip, at as u64 + 1);
        assert!(!step_over_stall_break(TITLE_HASH, base));
    }
}
