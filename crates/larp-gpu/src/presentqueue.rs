//! A host queue of the swap chain's own (`LARP_PRESENT_QUEUE=1`, off by default).
//!
//! Streamline holds the queue a swap chain was made on from each present
//! until the frames DLSS-G generates to it are done
//! (`eBlockPresentingClientQueue`, the only mode it has for D3D12). With the
//! swap chain on the graphics queue ([`crate::queues::GRAPHICS`]) the title's
//! next frame stands there for that long. With a direct queue of its own only
//! that queue is held, and the next frame's lists may run beside the
//! generation, as far as the card runs the two at once. No list of ours runs
//! on it: it takes the presents, and the waits and signals around them.
//!
//! The orders one queue gave by itself, kept with fences:
//!
//! - a present goes behind the lists that wrote its picture
//!   ([`PresentQueue::behind`]);
//! - the lists that write the next picture into the swap chain's buffers, and
//!   those Streamline copies a frame's inputs on, go behind the present before
//!   and what was generated to it ([`PresentQueue::hold`]): its copies and the
//!   buffers are read until then;
//! - the buffers are made again, and DLSS-G is switched off, only once that is
//!   done ([`PresentQueue::drained`]).
//!
//! XeSS frame generation makes its own swap chain on the graphics queue: the
//! switch does nothing there.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_COMMAND_QUEUE_DESC, D3D12_FENCE_FLAG_NONE,
    ID3D12CommandQueue, ID3D12Device, ID3D12Fence,
};

fn parse(raw: Option<&str>) -> bool {
    raw.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "on" | "true" | "yes"
        )
    })
}

/// Whether the swap chain gets a queue of its own.
fn on() -> bool {
    parse(std::env::var("LARP_PRESENT_QUEUE").ok().as_deref()) && !crate::xefg::on()
}

pub(crate) struct PresentQueue {
    queue: ID3D12CommandQueue,
    /// Signalled on `queue` behind each present: reached once the present is
    /// taken and Streamline lets the queue go on.
    fence: ID3D12Fence,
    /// The value last signalled. Written with the host's present lock held.
    sent: AtomicU64,
}

impl PresentQueue {
    /// The queue, if it is asked for. One that cannot be made leaves the
    /// swap chain on the graphics queue.
    pub(crate) fn asked(device: &ID3D12Device) -> Option<PresentQueue> {
        if !on() {
            return None;
        }
        match Self::make(device) {
            Ok(own) => {
                tracing::info!(
                    "host queues: the swap chain gets a queue of its own (LARP_PRESENT_QUEUE)"
                );
                Some(own)
            }
            Err(error) => {
                tracing::warn!(%error, "host queues: no queue of the swap chain's own (LARP_PRESENT_QUEUE); it is made on the graphics queue");
                None
            }
        }
    }

    fn make(device: &ID3D12Device) -> windows::core::Result<PresentQueue> {
        // SAFETY: plain object creation.
        unsafe {
            Ok(PresentQueue {
                queue: device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                    Type: D3D12_COMMAND_LIST_TYPE_DIRECT,
                    ..Default::default()
                })?,
                fence: device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?,
                sent: AtomicU64::new(0),
            })
        }
    }

    /// The queue the swap chain is made on.
    pub(crate) fn queue(&self) -> &ID3D12CommandQueue {
        &self.queue
    }

    fn done(&self, value: u64) -> bool {
        // SAFETY: a plain query. (A removed device reads as reached: its
        // error is met at the next call that reports one.)
        unsafe { self.fence.GetCompletedValue() >= value }
    }

    /// `graphics` runs nothing sent to it from here on before the last
    /// present is done with. Whether that put a wait on it.
    pub(crate) fn hold(&self, graphics: &ID3D12CommandQueue) -> windows::core::Result<bool> {
        let value = self.sent.load(Ordering::Acquire);
        if self.done(value) {
            return Ok(false);
        }
        // SAFETY: a live queue, and our fence at a value whose signal is on
        // our queue already.
        unsafe { graphics.Wait(&self.fence, value) }?;
        Ok(true)
    }

    /// The next present goes behind `value` of `fence`, whose signal is on
    /// its queue already.
    pub(crate) fn behind(&self, fence: &ID3D12Fence, value: u64) -> windows::core::Result<()> {
        // SAFETY: our queue and a live fence.
        unsafe { self.queue.Wait(fence, value) }
    }

    /// A present was made on our queue.
    pub(crate) fn presented(&self) -> windows::core::Result<()> {
        let value = self.sent.load(Ordering::Relaxed) + 1;
        // SAFETY: our queue and our fence.
        unsafe { self.queue.Signal(&self.fence, value) }?;
        self.sent.store(value, Ordering::Release);
        Ok(())
    }

    /// Waits here until the last present is done with, at most `limit`:
    /// whether it is.
    pub(crate) fn drained(&self, limit: Duration) -> bool {
        let value = self.sent.load(Ordering::Acquire);
        let started = Instant::now();
        while !self.done(value) {
            if started.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_an_explicit_yes_turns_it_on() {
        for raw in ["1", " on ", "TRUE", "yes"] {
            assert!(parse(Some(raw)), "{raw}");
        }
        for raw in [None, Some(""), Some("0"), Some("off"), Some("2")] {
            assert!(!parse(raw), "{raw:?}");
        }
    }

    /// A device without hardware, the graphics queue and its fence.
    #[cfg(windows)]
    fn bench() -> Option<(ID3D12Device, ID3D12CommandQueue, ID3D12Fence)> {
        use windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL_11_0;
        use windows::Win32::Graphics::Direct3D12::D3D12CreateDevice;
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory4};
        // SAFETY: plain creation of a standalone software device.
        let made = unsafe {
            CreateDXGIFactory1::<IDXGIFactory4>()
                .and_then(|f| f.EnumWarpAdapter::<IDXGIAdapter>())
                .and_then(|adapter| {
                    let mut device: Option<ID3D12Device> = None;
                    D3D12CreateDevice(&adapter, D3D_FEATURE_LEVEL_11_0, &mut device)?;
                    let device = device.unwrap();
                    let queue = device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())?;
                    let fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE)?;
                    Ok((device, queue, fence))
                })
        };
        made.inspect_err(|e| eprintln!("no software device here, not tested: {e}"))
            .ok()
    }

    #[cfg(windows)]
    fn reaches(fence: &ID3D12Fence, value: u64, limit: Duration) -> bool {
        let started = Instant::now();
        loop {
            // SAFETY: a plain query.
            if unsafe { fence.GetCompletedValue() } >= value {
                return true;
            }
            if started.elapsed() >= limit {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A held swap chain queue leaves the next frame's work running; what goes
    /// behind the present, and the present itself, keep their orders.
    #[cfg(windows)]
    #[test]
    fn a_held_present_holds_only_what_is_put_behind_it() {
        const SOON: Duration = Duration::from_secs(10);
        const HELD: Duration = Duration::from_millis(100);
        let Some((device, graphics, fence)) = bench() else {
            return;
        };
        let own = PresentQueue::make(&device).unwrap();
        // Nothing presented: no wait, nothing to drain.
        assert!(!own.hold(&graphics).unwrap());
        assert!(own.drained(Duration::ZERO));

        // SAFETY: live queues and fences of this test.
        unsafe {
            // The first present waits for its picture.
            own.behind(&fence, 1).unwrap();
            own.presented().unwrap();
            assert!(
                !own.drained(HELD),
                "a present ran before its picture was written"
            );
            graphics.Signal(&fence, 1).unwrap();
            assert!(own.drained(SOON));
            assert!(
                !own.hold(&graphics).unwrap(),
                "a present that is done with is waited for"
            );

            // The second is held as Streamline does it: a wait on the queue
            // the swap chain is on, put there by the call to Present.
            let generated: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap();
            own.behind(&fence, 1).unwrap();
            own.queue().Wait(&generated, 1).unwrap();
            own.presented().unwrap();
            graphics.Signal(&fence, 2).unwrap();
            assert!(
                reaches(&fence, 2, SOON),
                "the next frame's lists stand behind the generation"
            );
            assert!(own.hold(&graphics).unwrap());
            graphics.Signal(&fence, 3).unwrap();
            assert!(
                !reaches(&fence, 3, HELD),
                "the next picture was written while the last was read"
            );
            assert!(!own.drained(Duration::ZERO));
            generated.Signal(1).unwrap();
            assert!(reaches(&fence, 3, SOON));
            assert!(own.drained(SOON));
        }
    }
}
