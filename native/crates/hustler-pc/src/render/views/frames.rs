//! A list can still be recording when the next frame starts. Open and Ran keep
//! the heap pinned until the list is discarded or its own queue fence passes.
use super::*;

/// A version of the fixed slots and the two lists indexed by the same numbers.
pub(in crate::render) struct Visible {
    pub(super) heap: Heap,
    pub(super) shifts: Mapped,
    pub(super) strides: Mapped,
    shadow: Box<[AtomicU8]>,
}

impl Visible {
    fn new(device: &ID3D12Device) -> Result<Self, String> {
        Ok(Self {
            heap: Heap::new(device, D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV, SLOTS, true)?,
            shadow: (0..SLOTS).map(|_| AtomicU8::new(0)).collect(),
            shifts: Mapped::new(device, u64::from(SLOTS) * 4)?,
            strides: Mapped::new(device, u64::from(SLOTS) * 4)?,
        })
    }

    pub(in crate::render) fn card(&self, slot: u32) -> D3D12_GPU_DESCRIPTOR_HANDLE {
        self.heap.card(slot)
    }

    fn metadata(&self, slot: u32, shift: u32, stride: u32) {
        let prev = self.shadow[slot as usize].load(Relaxed);
        let new_shift = if shift == TRACED {
            TRACED_BIT
        } else if shift < 16 {
            shift as u8
        } else {
            SHIFT_OTHER
        };
        let new_state = new_shift | if stride != 0 { STRIDE_BIT } else { 0 };
        if new_shift == SHIFT_OTHER || prev & SHIFT_STATE != new_shift {
            self.shifts.put(slot, shift);
        }
        if stride != 0 || prev & STRIDE_BIT != 0 {
            self.strides.put(slot, stride);
        }
        if prev != new_state {
            self.shadow[slot as usize].store(new_state, Relaxed);
        }
    }
}

/// Persistent writes and publication share one lock. The ring has its own
/// disjoint allocations and never needs it. One bit per slot per heap.
pub(super) struct Publication {
    bound: bool,
    dirty: [Vec<u64>; RING_FRAMES],
    strides: Box<[u32]>,
}

impl Publication {
    pub(super) fn new() -> Self {
        Self {
            bound: false,
            dirty: std::array::from_fn(|_| vec![0; TITLE.div_ceil(64) as usize]),
            strides: vec![0; TITLE as usize].into_boxed_slice(),
        }
    }
}

impl Views {
    fn publication(&self) -> MutexGuard<'_, Publication> {
        self.publication.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn create_heap(&self, index: usize) -> Result<&Arc<Visible>, String> {
        let cell = &self.heaps[index];
        if let Some(heap) = cell.get() {
            return Ok(heap);
        }
        let visible = Visible::new(&self.device)?;
        self.copy_to(&visible.heap, 0, 0, RING);
        for (n, m) in [(1, &visible.shifts), (3, &visible.strides)] {
            self.raw(&visible.heap, SYSTEM + n, &m.resource, 0, (m.bytes / 4) as u32);
        }
        visible.metadata(ARENA, 0, 1);
        Ok(cell.get_or_init(|| Arc::new(visible)))
    }

    /// Catch up with the CPU heap before binding a retired version. File
    /// arrivals after this point stay staged until the next frame.
    pub(in crate::render) fn acquire(&self) -> Result<(u64, Arc<Visible>), String> {
        let mut publication = self.publication();
        let frame = self.now();
        let index = frame as usize % RING_FRAMES;
        let fresh = self.heaps[index].get().is_none();
        let visible = self.create_heap(index)?;
        if !publication.bound {
            let Publication { dirty, strides, .. } = &mut *publication;
            for (i, bits) in dirty[index].iter_mut().enumerate() {
                let mut changed = std::mem::take(bits);
                while changed != 0 {
                    let first = changed.trailing_zeros();
                    let count = (changed >> first).trailing_ones();
                    let start = i as u32 * 64 + first;
                    // A fresh heap already has all the descriptors, but still needs their metadata.
                    if !fresh {
                        self.copy_to(&visible.heap, start, start, count);
                    }
                    for slot in start..start + count {
                        let shift = self.shift_of[slot as usize].load(Relaxed);
                        visible.metadata(slot, shift, strides[slot as usize]);
                        changed &= changed - 1;
                    }
                }
            }
            publication.bound = true;
        }
        Ok((frame, visible.clone()))
    }

    pub(in crate::render) fn bind(&self, list: &ID3D12GraphicsCommandList7, visible: &Visible) {
        // SAFETY: the open list keeps its visible heap; samplers are permanent.
        unsafe { list.SetDescriptorHeaps(&[Some(visible.heap.heap.clone()), Some(self.samplers.heap.clone())]) };
    }

    pub(super) fn next_frame(&self) -> Option<u64> {
        let mut publication = self.publication();
        let next = self.now() + 1;
        // Even the timeout in Ends must not recycle a live heap or its ring blocks.
        if self.heaps[next as usize % RING_FRAMES].get().is_some_and(|h| Arc::strong_count(h) != 1) {
            return None;
        }
        self.blocks.frame();
        publication.bound = false;
        self.frame.store(next, Release);
        Some(next)
    }

    /// A block belongs to just one recorder in one frame. RR also writes
    /// views into that block and addresses them by their ring slot.
    pub(in crate::render) fn block(&self, frame: u64) -> Option<u64> {
        let block = self.blocks.try_take()?;
        self.owners[block as usize].store((frame as usize % RING_FRAMES) as u8, Relaxed);
        Some(block)
    }

    pub(super) fn ring(&self, slot: u32) -> &Visible {
        let block = ((slot - RING) / BLOCK) as usize;
        let index = self.owners[block].load(Relaxed) as usize;
        self.heaps[index].get().expect("a block in an acquired heap")
    }

    /// Title-authored records (including newly built ray structures) must
    /// be available in the current frame. File notifications pass None and
    /// never write a bound heap. Older frames are untouched in either case.
    pub(super) fn write(&self, slot: u32, va: u64, short: u32, immediate: Option<(u32, u32)>, create: impl FnOnce(D3D12_CPU_DESCRIPTOR_HANDLE)) {
        if slot >= RING {
            create(self.plain.at(slot));
            let visible = self.ring(slot);
            self.copy_to(&visible.heap, slot, slot, 1);
            let (shift, stride) = immediate.expect("ring slot");
            visible.metadata(slot, shift, stride);
            self.says(slot, va, short, shift);
            return;
        }
        let mut publication = self.publication();
        create(self.plain.at(slot));
        let i = slot as usize;
        let (shift, stride) = immediate.unwrap_or_default();
        publication.strides[i] = stride;
        for dirty in &mut publication.dirty {
            dirty[i / 64] |= 1 << (i % 64);
        }
        if immediate.is_some() && publication.bound {
            let index = self.now() as usize % RING_FRAMES;
            let visible = self.heaps[index].get().expect("a bound heap");
            self.copy_to(&visible.heap, slot, slot, 1);
            visible.metadata(slot, shift, stride);
            publication.dirty[index][i / 64] &= !(1 << (i % 64));
        }
        self.says(slot, va, short, shift);
        if immediate.is_some() {
            for copy in &self.file_copies[i] {
                copy.store(0, Release);
            }
        }
    }

    pub(super) fn copy_to(&self, heap: &Heap, to: u32, from: u32, count: u32) {
        // SAFETY: source is the plain heap, destination an unused range of a visible heap.
        unsafe { self.device.CopyDescriptorsSimple(count, heap.at(to), self.plain.at(from), D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) };
    }
}
