// VODKA Continued, 2026-12-31. Store resolved target planes in the descriptor cache entry.
// VODKA Continued, 2026-12-27. Native rendering and settings integration for PR #340. See native/NOTICE.md for credits.
//! Views of the textures a recorder draws into.
//!
//! The engine's target and depth views are descriptors of its own heaps; a recorder has two small heaps of ours and makes a view the first
//! time it binds one. A command list takes a target's descriptor in when it is bound, so a slot is free for another as soon as the
//! heap is full: nothing reads it later.
use std::sync::Arc;

use windows::Win32::Graphics::Direct3D12::*;

use super::decode::Part;
use super::fast::Map;
use super::layouts::{Bound, Layout, Range};
use super::resources::{Name, What};
use super::textures::{Tex, Textures, as_desc};
use crate::d3d::err;
use crate::title::get;

const COLOURS: u32 = 512;
const DEPTHS: u32 = 128;

/// What an engine's target view shows: the texture's object, its description and the view's words.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shows {
    pub(crate) object: usize,
    pub(crate) shape: [u32; 14],
    pub(crate) words: Option<[u32; 6]>,
}

/// What the engine's device writes for such a view into the 128 bytes there are for it ([`super::device`]).
#[repr(C)]
struct Record {
    tag: u32,
    described: u32,
    object: Name,
    words: [u32; 6],
}

/// Of targets, and of depth.
const TAGS: [u32; 2] = [u32::from_le_bytes(*b"tgPC"), u32::from_le_bytes(*b"dpPC")];

/// Writes the view of an object for the engine (`depth`: as depth; `words`: the view's description, if it has one).
///
/// # Safety
/// `record`: 128 bytes of the engine's for the view.
pub(super) unsafe fn write(record: u64, depth: bool, object: usize, words: Option<&[u32; 6]>) {
    let r = Record { tag: TAGS[usize::from(depth)], described: words.is_some().into(), object: Name::of(object), words: words.copied().unwrap_or_default() };
    // SAFETY: the caller's.
    unsafe { (record as *mut Record).write_unaligned(r) };
}

/// What such a view shows. `None`: it is none, or of nothing.
///
/// # Safety
/// `record`: 128 bytes of the engine's for one, or 0.
unsafe fn read(record: u64, depth: bool) -> Option<Shows> {
    if record == 0 {
        return None;
    }
    // SAFETY: the caller's.
    let r = unsafe { (record as *const Record).read_unaligned() };
    if r.tag != TAGS[usize::from(depth)] {
        return None;
    }
    match r.object.what()? {
        What::Texture { desc, .. } => Some(Shows { object: r.object.object, shape: desc, words: (r.described != 0).then_some(r.words) }),
        What::Buffer { .. } => None,
    }
}

/// A target view of ours. (It does not keep its texture alive: every recorder has hundreds of these, for longer than the engine has the textures.)
pub(crate) struct Target {
    pub(super) shows: Shows,
    pub(super) format: u32,
    /// The number of its texture.
    of: u32,
    pub(crate) at: D3D12_CPU_DESCRIPTOR_HANDLE,
    part: Part,
    layouts: [Layout; 2],
    count: u8,
}

impl Target {
    fn new(shows: Shows, of: u32, at: D3D12_CPU_DESCRIPTOR_HANDLE, words: [u32; 6], mut part: Part, depth: bool, planes: u32) -> Target {
        let (layouts, count) = if depth {
            // Depth views always start at plane zero. Each plane can be read-only independently.
            part.plane = 0;
            let layout = |p: u32| if words[2] >> p & 1 != 0 { Layout::DepthRead } else { Layout::Depth };
            ([layout(0), layout(1)], planes.min(2) as u8)
        } else {
            ([Layout::Target; 2], 1)
        };
        Target { shows, format: words[0], of, at, part, layouts, count }
    }

    pub(super) fn layouts(&self) -> &[Layout] {
        &self.layouts[..self.count as usize]
    }

    /// What it is bound as, with its texture.
    pub(crate) fn with<'a>(&'a self, tex: &'a Arc<Tex>) -> impl Iterator<Item = Bound> + 'a {
        self.layouts().iter().enumerate().map(|(i, &layout)| Bound {
            tex: tex.clone(),
            range: Range::of_part(&self.part, self.part.plane + i as u32),
            layout,
        })
    }
}

struct Small {
    heap: ID3D12DescriptorHeap,
    step: usize,
    count: u32,
    next: u32,
}

impl Small {
    fn new(device: &ID3D12Device, kind: D3D12_DESCRIPTOR_HEAP_TYPE, count: u32) -> Result<Small, String> {
        // SAFETY: plain creations and queries.
        unsafe {
            let heap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC { Type: kind, NumDescriptors: count, ..Default::default() })
                .map_err(err("a heap for targets"))?;
            Ok(Small { heap, step: device.GetDescriptorHandleIncrementSize(kind) as usize, count, next: 0 })
        }
    }
    fn at(&self, n: u32) -> D3D12_CPU_DESCRIPTOR_HANDLE {
        // SAFETY: a plain query.
        D3D12_CPU_DESCRIPTOR_HANDLE { ptr: unsafe { self.heap.GetCPUDescriptorHandleForHeapStart() }.ptr + n as usize * self.step }
    }
}

pub(crate) struct Targets {
    device: ID3D12Device,
    colour: Small,
    depth: Small,
    /// By the handle of the engine's view.
    known: [Map<u64, Target>; 2],
}

impl Targets {
    pub(crate) fn new(device: &ID3D12Device) -> Result<Targets, String> {
        Ok(Targets {
            device: device.clone(),
            colour: Small::new(device, D3D12_DESCRIPTOR_HEAP_TYPE_RTV, COLOURS)?,
            depth: Small::new(device, D3D12_DESCRIPTOR_HEAP_TYPE_DSV, DEPTHS)?,
            known: Default::default(),
        })
    }

    /// Makes sure that the targets of one draw find slots without going round: what was bound before may be written over.
    /// Returns `true` if either descriptor heap wrapped and cleared its cached handles.
    pub(crate) fn room(&mut self) -> bool {
        let mut wrapped = false;
        for (heap, known) in [&mut self.colour, &mut self.depth].into_iter().zip(&mut self.known) {
            if heap.next + 8 > heap.count {
                heap.next = 0;
                known.clear();
                wrapped = true;
            }
        }
        wrapped
    }

    /// The texture of the engine's target view object `view`, and our view of it.
    ///
    /// # Safety
    /// `view` is a target (`depth`: depth) view of the engine's, alive.
    pub(crate) unsafe fn get(&mut self, textures: &Textures, view: usize, depth: bool) -> Result<(Arc<Tex>, &Target), String> {
        // SAFETY: the caller's.
        let handle = unsafe { get::<u64>(view + 0x20) };
        // SAFETY: as above.
        let shows = unsafe { read(handle, depth) }.ok_or("a target view of nothing")?;
        let tex = textures.of(shows.object, &shows.shape).ok_or("a target without a texture")?;
        let known = &mut self.known[usize::from(depth)];
        if known.get(&handle).is_none_or(|t| t.shows != shows || t.of != tex.id) {
            let heap = if depth { &mut self.depth } else { &mut self.colour };
            debug_assert!(heap.next < heap.count, "room() was not asked for");
            let at = heap.at(heap.next);
            let (words, part) = tex
                .target_view(shows.words.as_ref(), depth)
                .ok_or_else(|| format!("a target view the texture does not have: {:?} of {:?}", shows.words, tex.title))?;
            // SAFETY: a view of a live texture in a slot of ours.
            unsafe {
                if depth {
                    self.device.CreateDepthStencilView(&tex.resource, Some(&as_desc::<D3D12_DEPTH_STENCIL_VIEW_DESC, 6>(&words)), at);
                } else {
                    self.device.CreateRenderTargetView(&tex.resource, Some(&as_desc::<D3D12_RENDER_TARGET_VIEW_DESC, 6>(&words)), at);
                }
            }
            heap.next += 1;
            known.insert(handle, Target::new(shows, tex.id, at, words, part, depth, tex.planes));
        }
        Ok((tex, &known[&handle]))
    }
}

#[test]
fn target_planes_use_the_resolved_view() {
    let shows = Shows { object: 1, shape: [0; 14], words: None };
    let part = Part { first_mip: 2, mips: 1, first_slice: 4, slices: 3, plane: 1 };
    let make = |depth, planes, flags| Target::new(shows, 2, Default::default(), [0, 0, flags, 0, 0, 0], part, depth, planes);
    let colour = make(false, 2, 3);
    assert_eq!(colour.part, part);
    assert_eq!(colour.layouts(), [Layout::Target]);
    let depth = make(true, 3, 1);
    assert_eq!(depth.part, Part { plane: 0, ..part });
    assert_eq!(depth.layouts(), [Layout::DepthRead, Layout::Depth]);
    assert_eq!(make(true, 2, 2).layouts(), [Layout::Depth, Layout::DepthRead]);
    assert_eq!(make(true, 1, 3).layouts(), [Layout::DepthRead]);
    assert!(make(true, 0, 0).layouts().is_empty());
}
