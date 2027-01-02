// VODKA Continued, 2026-12-31. Omit the instance table when neither builds nor captures need it.
// VODKA Continued, 2026-12-26. Extend ClemEsBot1's instance guard to compacted structures.
// https://git.gtahub.st/ClemEsBot1/vodka-continued/commit/d400e8dd7a39c2ddb2f8676a94e706d290329264
// VODKA Continued, 2026-12-26. Stage short ray tracing size queries without heap allocations.
// VODKA Continued, 2026-12-30. Retain ray build scratch through the lists that use it.
//! Structures rays are traced through (`docs/PC_RENDER.md`, "Structures").
//!
//! The engine describes geometry, asks how big a structure of it gets, takes memory for it, and has it built, updated and made smaller by the
//! console's builder. Here the card's own builder does that, and the engine deals in the card's own addresses: the memory it takes for
//! structures is a [`Field`] of ours. So what it writes into its lists of instances, binds, compares and gives back is right as it stands, and
//! nothing is looked up or exchanged on the way.
//!
//! Three things a PC's builder does not know are done for it here and in the recorder's part ([`super::recorder`], `structures.rs`):
//!
//! * Triangles whose corners are packed in blocks and positions in 8 bytes are unpacked just before a build ([`Geometry`]).
//! * A structure that comes finished in one of the game's files is the console's own. The geometry it was made of comes with it, and it is
//!   built from that.
//! * A program that hit something reads the triangle's corners out of the console's structure. They are kept in a pool beside ours.
use std::collections::{BTreeMap, VecDeque};
use std::hash::Hasher;
use std::ops::Not;
use std::sync::atomic::{
    AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock, RwLockReadGuard, RwLockWriteGuard, Weak};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory4};
use windows::core::{Interface, w};

use super::fast::{Map, Sum};
use super::field::{ALIGN, Field};
use super::mapper::Mapper;
use super::views::Mapped;
use crate::d3d::err;
use crate::title::get;

/// Addresses for structures; and for what is kept beside them, which programs reach by 32 bits.
const SPAN: u64 = 2 << 30;
const POOL: u64 = 4 << 30;
/// "Nowhere", where a program looks for the triangles it hit.
pub(super) const NOWHERE: u32 = u32::MAX;
/// What the list of places says of a structure whose triangles are not kept. (Of memory without one it says [`NOWHERE`].)
const UNKEPT: u32 = NOWHERE - 1;

/// Kinds of structures, as the API numbers them: one of instances, one of geometry.
pub(super) const TOP: u32 = 0;
const BOTTOM: u32 = 1;
pub(super) const ALLOW_UPDATE: u32 = 1;
pub(super) const ALLOW_COMPACTION: u32 = 2;
const FAST_TRACE: u32 = 4;
const FAST_BUILD: u32 = 8;
const PERFORM_UPDATE: u32 = 0x20;
/// The flags a PC has. (The engine's others are the console's own.)
const KNOWN: u32 = 0x3f;

/// Formats the console has and a PC does not: numbers of corners packed in blocks (a PC's "16 bits of any kind"), positions in 8 bytes (a
/// PC's two floats).
const PACKED: u32 = 53;
const SMALL: u32 = 16;
const NUMBERS_16: u32 = 57;
const NUMBERS_32: u32 = 42;
const FLOATS_3: u32 = 6;
/// The bytes in front of positions in 8 bytes that say how to read them.
pub(super) const SMALL_HEAD: u64 = 32;
/// Words before a packed buffer's blocks, and the least it has behind them.
pub(super) const PACKED_HEAD: u64 = 12;

fn parse_force_opaque(value: Option<&str>) -> bool {
    value.is_some_and(|v| ["1", "true", "yes", "on"].iter().any(|s| v.trim().eq_ignore_ascii_case(s)))
}

// Size queries, builds and updates must agree on geometry flags for the life of the process.
fn force_opaque() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        let enabled = parse_force_opaque(std::env::var("LARP_RT_FORCE_OPAQUE").ok().as_deref());
        if enabled {
            tracing::info!("PC renderer: LARP_RT_FORCE_OPAQUE enabled, marking ray tracing triangles opaque");
        }
        enabled
    })
}

/// What a structure is made of: the API's description of it, as the engine has written it.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Inputs {
    pub(super) kind: u32,
    pub(super) flags: u32,
    /// Geometries, or instances.
    pub(super) count: u32,
    /// Geometries: one behind the other (0), or an address for each.
    layout: u32,
    /// Where they are.
    pub(super) at: u64,
}

impl Inputs {
    /// A structure rays go through without hitting anything.
    pub(super) fn of_nothing() -> Inputs {
        Inputs { kind: BOTTOM, flags: FAST_TRACE, count: 0, layout: 0, at: 0 }
    }

    #[cfg(test)]
    pub(super) fn new(kind: u32, flags: u32, count: u32, at: u64) -> Inputs {
        Inputs { kind, flags, count, layout: 0, at }
    }

    /// The flags for the card's builder. Rays go through the structures of instances many times a frame, and they are small: they are built to
    /// be traced fast, not to be built fast.
    pub(super) fn wanted(&self) -> u32 {
        let flags = self.flags & KNOWN & !PERFORM_UPDATE;
        if self.kind == TOP && flags & FAST_BUILD != 0 { flags & !FAST_BUILD | FAST_TRACE } else { flags }
    }

    fn geometry_indices(&self) -> std::ops::Range<usize> {
        0..if self.kind == TOP || self.at == 0 { 0 } else { self.count as usize }
    }

    /// # Safety
    /// `i` is in `geometry_indices()` and the description and any pointers are alive for the call.
    unsafe fn geometry(&self, i: usize) -> Geometry {
        // SAFETY: the caller's, in a flat array or behind an array of addresses.
        unsafe { Geometry(if self.layout == 0 { get(self.at as usize + 56 * i) } else { get(get::<usize>(self.at as usize + 8 * i)) }) }
    }

    /// The geometries of a structure (none of one of instances).
    ///
    /// # Safety
    /// The engine's own, alive for the call.
    pub(super) unsafe fn geometries(&self) -> Vec<Geometry> {
        // SAFETY: the caller's, exactly the entries in the description.
        self.geometry_indices().map(|i| unsafe { self.geometry(i) }).collect()
    }

    /// A number for all that must be the same for a structure to be brought up to date and not built anew.
    pub(super) fn sum(&self, geometries: &[Geometry]) -> u64 {
        let mut sum = Sum::default();
        sum.write_u32(self.kind);
        sum.write_u32(self.wanted());
        // (Instances come and go: a structure of them is always built.)
        sum.write_u32(if self.kind == TOP { 0 } else { self.count });
        for g in geometries {
            let [kind, transform, formats, counts, ..] = g.0;
            [kind, u64::from(transform != 0), formats, counts].iter().for_each(|&w| sum.write_u64(w));
        }
        sum.finish()
    }
}

/// One geometry of a structure: the API's description with the console's formats in it. In words of 8 bytes: what it is and its flags; where
/// it is moved to (an address of 3 rows of 4 floats, or 0); the formats of the corners' numbers and of the corners; how many of each; where the
/// numbers are; where the corners are; from one to the next. Boxes have how many, where, and from one to the next from the second word on.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Geometry(pub(super) [u64; 7]);

impl Geometry {
    /// (Everything else the API knows is boxes.)
    pub(super) fn of_triangles(&self) -> bool {
        self.0[0] as u32 == 0
    }
    pub(super) fn transform(&self) -> u64 {
        if self.of_triangles() { self.0[1] } else { 0 }
    }
    /// The formats of the corners' numbers and of the corners.
    fn formats(&self) -> (u32, u32) {
        (self.0[2] as u32, (self.0[2] >> 32) as u32)
    }
    /// How many numbers of corners and how many corners there are.
    pub(super) fn counts(&self) -> (u32, u32) {
        let (numbers, corners) = (self.0[3] as u32, (self.0[3] >> 32) as u32);
        (if self.formats().0 == 0 { 0 } else { numbers }, corners)
    }
    pub(super) fn numbers_at(&self) -> u64 {
        self.0[4]
    }
    /// Where the corners (or the boxes) are.
    pub(super) fn corners_at(&self) -> u64 {
        if self.of_triangles() { self.0[5] } else { self.0[2] }
    }
    /// Bytes from one corner (or box) to the next. (The highest of the 16 bits the console has for it says something else.)
    pub(super) fn stride(&self) -> u64 {
        if self.of_triangles() { self.0[6] & 0x7fff } else { self.0[3] }
    }
    /// A packed triangle's first and last corner change places.
    pub(super) fn turned(&self) -> bool {
        self.of_triangles() && self.0[6] & 0x8000 != 0
    }
    pub(super) fn packed(&self) -> bool {
        self.of_triangles() && self.formats().0 == PACKED
    }
    pub(super) fn small(&self) -> bool {
        self.of_triangles() && self.formats().1 == SMALL
    }

    pub(super) fn triangles(&self) -> u32 {
        if !self.of_triangles() {
            return 0;
        }
        let (numbers, corners) = self.counts();
        (if self.formats().0 == 0 { corners } else { numbers }) / 3
    }

    /// The bytes its corners' numbers take when they are unpacked (two triangles at a time), and its corners.
    pub(super) fn unpacked(&self) -> [u64; 2] {
        let numbers = if self.packed() { 12 * u64::from(self.triangles().div_ceil(2)) } else { 0 };
        let corners = if self.small() { 12 * u64::from(self.counts().1) } else { 0 };
        [numbers, corners].map(|n| n.next_multiple_of(ALIGN))
    }

    /// The bytes of its corners' numbers and of its corners, as the engine has them, at least.
    pub(super) fn bytes(&self) -> [u64; 2] {
        let (numbers, corners) = self.counts();
        let of_numbers = match self.formats().0 {
            0 => 0,
            PACKED => PACKED_HEAD + 4 * u64::from(self.triangles()),
            NUMBERS_32 => 4 * u64::from(numbers),
            _ => 2 * u64::from(numbers),
        };
        let all = if self.of_triangles() { u64::from(corners) } else { self.0[1] };
        [of_numbers, all * self.stride()]
    }

    /// For the card: `places` are where it is moved to, its corners' numbers and its corners (or boxes), the way the card takes them.
    pub(super) fn for_card(&self, places: [u64; 3]) -> D3D12_RAYTRACING_GEOMETRY_DESC {
        self.for_card_with_opacity(places, force_opaque())
    }

    fn for_card_with_opacity(&self, places: [u64; 3], opaque: bool) -> D3D12_RAYTRACING_GEOMETRY_DESC {
        let [transform, numbers_at, corners_at] = places;
        let mut flags = D3D12_RAYTRACING_GEOMETRY_FLAGS((self.0[0] >> 32) as i32 & 3);
        if !self.of_triangles() {
            let boxes = D3D12_RAYTRACING_GEOMETRY_AABBS_DESC {
                AABBCount: self.0[1],
                AABBs: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: corners_at, StrideInBytes: self.stride() },
            };
            return D3D12_RAYTRACING_GEOMETRY_DESC {
                Type: D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS,
                Flags: flags,
                Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 { AABBs: boxes },
            };
        }
        if opaque {
            flags |= D3D12_RAYTRACING_GEOMETRY_FLAG_OPAQUE;
        }
        let (numbers, corners) = self.counts();
        let (of_numbers, of_corners) = self.formats();
        let triangles = D3D12_RAYTRACING_GEOMETRY_TRIANGLES_DESC {
            Transform3x4: transform,
            IndexFormat: DXGI_FORMAT(if self.packed() { NUMBERS_16 } else { of_numbers } as i32),
            VertexFormat: DXGI_FORMAT(self.corners_format() as i32),
            IndexCount: if self.packed() { 3 * self.triangles() } else { numbers },
            VertexCount: corners,
            IndexBuffer: numbers_at,
            VertexBuffer: D3D12_GPU_VIRTUAL_ADDRESS_AND_STRIDE { StartAddress: corners_at, StrideInBytes: if of_corners == SMALL { 12 } else { self.stride() } },
        };
        D3D12_RAYTRACING_GEOMETRY_DESC { Type: D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES, Flags: flags, Anonymous: D3D12_RAYTRACING_GEOMETRY_DESC_0 { Triangles: triangles } }
    }

    /// The format of its corners on the card.
    pub(super) fn corners_format(&self) -> u32 {
        if self.small() { FLOATS_3 } else { self.formats().1 }
    }
    /// The bytes of one of its corners' numbers on the card.
    pub(super) fn number_bytes(&self) -> u32 {
        match self.formats().0 {
            0 => 0,
            NUMBERS_32 => 4,
            _ => 2,
        }
    }
}

/// What a structure was built as.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Built {
    pub(super) flags: u32,
    /// See [`Inputs::sum`].
    pub(super) sum: u64,
    /// Made smaller since.
    pub(super) small: bool,
    /// A top-level structure contains instances and cannot itself be one.
    pub(super) top: bool,
}

impl Built {
    // The instance shader clears a stale address only for NOWHERE. UNKEPT
    // still names valid geometry, just without a copy of its triangles.
    fn instance_place(self, place: Option<u32>) -> u32 {
        if self.top { NOWHERE } else { place.unwrap_or(UNKEPT) }
    }
}

/// A file entry carries its record between tables. The unpack call can also identify a copy by its packed source.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct FileOwner {
    pub record: usize,
    pub source: u64,
}

impl FileOwner {
    fn matches(self, other: Self) -> bool {
        // A record can be reused or copied. When both packed sources are known they identify the unpack.
        if self.source != 0 && other.source != 0 { self.source == other.source } else { self.record == other.record }
    }
}

/// Memory of one structure.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Taken {
    /// The same address can be dealt out again while another context prepares its build.
    generation: u64,
    pub(super) len: u64,
    /// The file's geometry record, independent of the table slot carrying the entry.
    file: Option<FileOwner>,
    /// It lies in the stretch the engine deals out by itself.
    dealt: bool,
    pub(super) built: Option<Built>,
    /// What is kept beside it, in the pool: where, and how much.
    beside: Option<(u64, u64)>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Compaction {
    Copied,
    Changed,
    NotAllowed,
}

impl Taken {
    pub(super) fn place(&self) -> u32 {
        self.beside.map_or(NOWHERE, |(place, _)| place as u32)
    }
}

/// Keep the batch's destinations stable from its first table write through its last build.
pub(super) struct Recording<'a> {
    rays: &'a Rays,
    taken: RwLockWriteGuard<'a, Map<u64, Taken>>,
}

impl Recording<'_> {
    pub(super) fn current(&self, address: u64, target: &Taken) -> bool {
        self.taken.get(&address.wrapping_sub(self.rays.structures.va)) == Some(target)
    }

    pub(super) fn publish(&mut self, address: u64, built: Built) {
        let at = address - self.rays.structures.va;
        let t = self.taken.get_mut(&at).expect("validated under the same lock");
        t.built = Some(built);
        self.rays.place_table().put((at / ALIGN) as u32, built.instance_place(t.beside.map(|(place, _)| place as u32)));
        self.rays.generation.fetch_add(1, Release);
        self.rays.notes("built", at, built.flags.into());
    }
}

/// Recent file registrations and releases, including the addresses before the entry was rewritten.
struct FileEvent {
    frame: u64,
    what: &'static str,
    file: FileOwner,
    original: u64,
    to: u64,
}

/// Programs of ours that run for builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Program {
    Triangles,
    Corners,
    Positions,
    Instances,
}

const CODE: [&[u8]; 4] = [
    include_bytes!(concat!(env!("OUT_DIR"), "/rays_triangles.dxil")),
    include_bytes!(concat!(env!("OUT_DIR"), "/rays_corners.dxil")),
    include_bytes!(concat!(env!("OUT_DIR"), "/rays_positions.dxil")),
    include_bytes!(concat!(env!("OUT_DIR"), "/rays_instances.dxil")),
];

/// Cumulative counters, per-log peaks and the latest memory budget.
#[derive(Default)]
pub(crate) struct Counts {
    pub(super) built: AtomicU64,
    pub(super) updated: AtomicU64,
    /// Those the engine wanted brought up to date, but there was nothing the same to start from.
    pub(super) anew: AtomicU64,
    pub(super) of_files: AtomicU64,
    pub(super) of_instances: AtomicU64,
    pub(super) instances: AtomicU64,
    pub(super) made_small: AtomicU64,
    pub(super) unpacked: AtomicU64,
    pub(super) triangles: AtomicU64,
    /// Sizes the engine asked for; memory it took and gave back; what there was none for.
    asked: AtomicU64,
    taken: AtomicU64,
    given_back: AtomicU64,
    refused: AtomicU64,
    missing_files: AtomicU64,
    missing_builds: AtomicU64,
    recovered: AtomicU64,
    /// Peak materials and new file structures since the last line.
    materials: AtomicU64,
    files_new: AtomicU64,
    /// Frames that reached the limit for new file structures since startup.
    files_full: AtomicU64,
    /// Peak bytes counted since the last line and the latest usable budget.
    counted: AtomicU64,
    allowed: AtomicU64,
}

/// Owned by the open list, then by the submitted batch until its fence passes.
#[derive(Default)]
pub(super) struct Compactions {
    /// An empty fallback also uses the recorder's scratch buffer, which can grow before the list runs.
    scratch: Mutex<Vec<ID3D12Resource>>,
}

impl Compactions {
    pub(super) fn keep(&self, buffer: &ID3D12Resource) {
        let mut scratch = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
        if scratch.last() != Some(buffer) {
            scratch.push(buffer.clone());
        }
    }
}

struct PendingCopy {
    list: Weak<Compactions>,
    frame: u64,
    endpoints: [u64; 2],
    beside: Option<u64>,
}

#[derive(Default)]
struct Reservations {
    stretches: Vec<(u64, u64)>,
    /// Disjoint arena pieces by start, with their exclusive ends. A shifted reuse must not leave an old start live.
    live: BTreeMap<u64, u64>,
    copies: Vec<PendingCopy>,
    /// The engine can deal out overlapping pieces immediately, even before the first list is submitted.
    pieces: Vec<(std::ops::Range<u64>, Weak<Compactions>)>,
}

/// See the module.
pub(crate) struct Rays {
    device: ID3D12Device5,
    structures: Field,
    /// Where the triangles of a structure's geometry are kept, and for one of instances where each instance's are.
    pool: Field,
    /// For every [`ALIGN`] bytes of the structures' memory: where in the pool the triangles of the one that begins there are.
    /// Only builds and a requested ray capture can read this table.
    places: Option<Mapped>,
    /// By their places. Each belongs to whoever took it, until it is given back.
    taken: RwLock<Map<u64, Taken>>,
    /// Bumped on every mutation to `taken` so per-recorder inline caches can validate lock-free.
    generation: AtomicU64,
    reservations: Mutex<Reservations>,
    pub(super) signature: ID3D12RootSignature,
    programs: [ID3D12PipelineState; 4],
    /// A structure with no instances, for programs whose own is not there.
    pub(super) nothing: u64,
    /// The bytes a structure without geometry takes.
    pub(super) least: u64,
    /// Structures are built (else rays hit nothing, for a comparison).
    on: bool,
    /// Flags a structure is not brought up to date with, though it was built with them.
    not_again: u32,
    /// A Radeon may never come back from rays into a structure with nothing in it, where the engine has one it has not built yet: such work is left out.
    pub(super) waits_for_built: bool,
    frame: AtomicU64,
    /// What became of each structure, if somebody looks at them ([`super::listing::follows_rays`]): when, what, its address, and a number.
    past: Mutex<Vec<(u64, &'static str, u64, u64)>>,
    files: Mutex<VecDeque<FileEvent>>,
    pub(super) counts: Counts,
}

// SAFETY: D3D12 objects are free-threaded; the rest is atomics and mutexes.
unsafe impl Send for Rays {}
// SAFETY: as above.
unsafe impl Sync for Rays {}

/// What reads and writes structures, and what builds them, waits for what did before.
pub(super) fn barrier(list: &ID3D12GraphicsCommandList7) {
    let structures = D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_BUILD_RAYTRACING_ACCELERATION_STRUCTURE | D3D12_BARRIER_SYNC_COPY_RAYTRACING_ACCELERATION_STRUCTURE,
        SyncAfter: D3D12_BARRIER_SYNC_ALL,
        AccessBefore: D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
        AccessAfter: D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_WRITE | D3D12_BARRIER_ACCESS_RAYTRACING_ACCELERATION_STRUCTURE_READ,
    };
    let memory = D3D12_GLOBAL_BARRIER {
        SyncBefore: D3D12_BARRIER_SYNC_ALL,
        SyncAfter: D3D12_BARRIER_SYNC_ALL,
        AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
    };
    let all = [memory, structures];
    let group = D3D12_BARRIER_GROUP {
        Type: D3D12_BARRIER_TYPE_GLOBAL,
        NumBarriers: all.len() as u32,
        Anonymous: D3D12_BARRIER_GROUP_0 { pGlobalBarriers: all.as_ptr() },
    };
    // SAFETY: a list of the caller's; the barriers live for the call.
    unsafe { list.Barrier(&[group]) };
}

/// The API's description of a build's inputs. (`descriptions` has to live as long as it is used.)
pub(super) fn inputs(kind: u32, flags: u32, count: u32, instances: u64, descriptions: &[D3D12_RAYTRACING_GEOMETRY_DESC]) -> D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
    D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS {
        Type: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_TYPE(kind as i32),
        Flags: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_BUILD_FLAGS(flags as i32),
        NumDescs: count,
        DescsLayout: D3D12_ELEMENTS_LAYOUT_ARRAY,
        Anonymous: if kind == TOP {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { InstanceDescs: instances }
        } else {
            D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS_0 { pGeometryDescs: descriptions.as_ptr() }
        },
    }
}

/// The builder needs to know which addresses are present. Keep the descriptions alive through the query.
fn with_prebuild<T>(geometries: impl ExactSizeIterator<Item = Geometry>, query: impl FnOnce(&[D3D12_RAYTRACING_GEOMETRY_DESC]) -> T) -> T {
    let n = geometries.len();
    if n == 0 {
        return query(&[]);
    }
    let there = |present| if present { ALIGN } else { 0 };
    let mut descriptions = geometries.map(|g| g.for_card([there(g.transform() != 0), there(g.counts().0 != 0), ALIGN]));
    if n == 1 {
        return query(&[descriptions.next().expect("one geometry")]);
    }
    const INLINE: usize = 4;
    if n <= INLINE {
        let mut local = [D3D12_RAYTRACING_GEOMETRY_DESC::default(); INLINE];
        for (slot, description) in local.iter_mut().zip(descriptions) {
            *slot = description;
        }
        return query(&local[..n]);
    }
    query(&descriptions.collect::<Vec<_>>())
}

/// How much a structure takes, a build's own notes, and an update's.
fn ask(device: &ID3D12Device5, inputs: &D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_INPUTS) -> [u64; 3] {
    let mut info = D3D12_RAYTRACING_ACCELERATION_STRUCTURE_PREBUILD_INFO::default();
    // SAFETY: a description that lives for the call, and our own answer.
    unsafe { device.GetRaytracingAccelerationStructurePrebuildInfo(inputs, &mut info) };
    [info.ResultDataMaxSizeInBytes, info.ScratchDataSizeInBytes, info.UpdateScratchDataSizeInBytes].map(|n| n.max(1).next_multiple_of(ALIGN))
}

/// A buffer of the card's own memory that builds work in: programs of ours and the builder read some of it and write some at the same time.
/// (It is made without a state for the whole of it, which would be one or the other.)
pub(super) fn own_buffer(device: &ID3D12Device, bytes: u64) -> Result<ID3D12Resource, String> {
    let desc = D3D12_RESOURCE_DESC1 {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let properties = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let device: ID3D12Device10 = device.cast().map_err(err("the device is no ID3D12Device10"))?;
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: a plain creation.
    unsafe { device.CreateCommittedResource3(&properties, D3D12_HEAP_FLAG_NONE, &desc, D3D12_BARRIER_LAYOUT_UNDEFINED, None, None, None, &mut made) }
        .map_err(err("a buffer for builds"))?;
    let made = made.ok_or("no buffer for builds")?;
    // SAFETY: a name for whoever looks at a capture.
    let _ = unsafe { made.SetName(w!("the builds' bench")) };
    Ok(made)
}

fn place_bytes(on: bool, capture: impl FnOnce() -> bool) -> Option<u64> {
    (on || capture()).then_some(SPAN / ALIGN * 4)
}

impl Rays {
    /// `mapper`: who puts memory behind the structures' addresses.
    pub(crate) fn new(device: &ID3D12Device, mapper: &Arc<Mapper>) -> Result<Rays, String> {
        let on = std::env::var("LARP_PC_RENDER_RAYS").is_ok_and(|v| v.trim() == "0").not();
        Self::with_builds(device, mapper, on)
    }

    fn with_builds(device: &ID3D12Device, mapper: &Arc<Mapper>, on: bool) -> Result<Rays, String> {
        let mut options = D3D12_FEATURE_DATA_D3D12_OPTIONS5::default();
        // SAFETY: a plain query into our own structure.
        unsafe { device.CheckFeatureSupport(D3D12_FEATURE_D3D12_OPTIONS5, (&raw mut options).cast(), size_of_val(&options) as u32) }.map_err(err("options 5"))?;
        if options.RaytracingTier.0 < D3D12_RAYTRACING_TIER_1_1.0 {
            return Err("this card traces no rays out of ordinary programs (DXR 1.1), which the game's light needs".into());
        }
        let own: ID3D12Device5 = device.cast().map_err(err("the device's ray tracing"))?;
        // SAFETY: plain creations; programs of ours, whose root signature stands in each of them.
        let (queue, signature, programs) = unsafe {
            let queue: ID3D12CommandQueue = device
                .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
                .map_err(err("the structures' queue"))?;
            let signature: ID3D12RootSignature = device.CreateRootSignature(0, CODE[0]).map_err(err("the builds' root signature"))?;
            let make = |code: &[u8]| {
                let mut desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::ManuallyDrop::new(Some(signature.clone())),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                };
                let made = device.CreateComputePipelineState::<ID3D12PipelineState>(&desc);
                std::mem::ManuallyDrop::drop(&mut desc.pRootSignature);
                made.map_err(err("a program for builds"))
            };
            (queue, signature.clone(), [make(CODE[0])?, make(CODE[1])?, make(CODE[2])?, make(CODE[3])?])
        };
        let structures = Field::new(device, mapper, SPAN, true)?;
        let pool = Field::new(device, mapper, POOL, false)?;
        // A capture can start on a later frame even when builds are disabled.
        let places = if let Some(bytes) = place_bytes(on, super::listing::follows_rays) {
            let places = Mapped::new(device, bytes)?;
            // SAFETY: the whole mapping, which is ours.
            unsafe { std::ptr::write_bytes(places.cpu as *mut u8, 0xff, places.bytes as usize) };
            Some(places)
        } else {
            None
        };
        let least = ask(&own, &inputs(BOTTOM, FAST_TRACE, 0, 0, &[]))[0];
        let nothing = empty(device, &own, &queue, &structures, mapper)?;
        // (The first of the pool is nobody's and stays noughts: where a program is led there, no triangle is found.)
        pool.take(ALIGN)?;
        force_opaque();
        Ok(Rays {
            device: own,
            nothing,
            least,
            on,
            not_again: if vendor(device) == Some(0x10DE) { ALLOW_COMPACTION } else { 0 },
            waits_for_built: vendor(device) == Some(0x1002),
            structures,
            pool,
            places,
            taken: RwLock::default(),
            generation: AtomicU64::new(1),
            reservations: Mutex::default(),
            signature,
            programs,
            frame: AtomicU64::new(0),
            past: Mutex::default(),
            files: Mutex::default(),
            counts: Counts::default(),
        })
    }

    /// Structures are built.
    pub(super) fn on(&self) -> bool {
        self.on
    }

    /// The flags a structure built with `flags` is brought up to date with.
    pub(super) fn again(&self, flags: u32) -> u32 {
        flags & !self.not_again | PERFORM_UPDATE
    }

    pub(super) fn program(&self, which: Program) -> &ID3D12PipelineState {
        &self.programs[which as usize]
    }

    fn taken_read(&self) -> RwLockReadGuard<'_, Map<u64, Taken>> {
        self.taken.read().unwrap_or_else(|e| e.into_inner())
    }

    fn taken_write(&self) -> RwLockWriteGuard<'_, Map<u64, Taken>> {
        self.taken.write().unwrap_or_else(|e| e.into_inner())
    }

    #[inline]
    pub(super) fn generation(&self) -> u64 {
        self.generation.load(Acquire)
    }

    /// Single-lookup query for both whether rays can be traced into a structure (as [`Self::traceable`]) and its `beside` pool offset.
    pub(super) fn bound(&self, address: u64) -> Option<(bool, Option<u64>)> {
        if !self.holds(address) {
            return None;
        }
        self.taken_read().get(&(address - self.structures.va)).map(|t| (matches!(t.built, Some(Built { top: true, .. })), t.beside.map(|(place, _)| place)))
    }

    fn reservations(&self) -> MutexGuard<'_, Reservations> {
        self.reservations.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The card's address of the pool, and what programs that look instances up in it want to know of the structures' memory.
    pub(super) fn pool(&self) -> u64 {
        self.pool.va
    }

    fn place_table(&self) -> &Mapped {
        self.places.as_ref().expect("ray builds and captures have an instance table")
    }

    pub(super) fn places(&self) -> (u64, [u32; 3]) {
        (self.place_table().va, [self.structures.va as u32, (self.structures.va >> 32) as u32, (SPAN / ALIGN) as u32])
    }

    /// An address lies in the structures' memory.
    pub(crate) fn holds(&self, at: u64) -> bool {
        at.wrapping_sub(self.structures.va) < SPAN
    }

    // What the engine asks.

    /// How big a structure gets.
    pub(super) fn sizes(&self, of: &Inputs, geometries: &[Geometry]) -> [u64; 3] {
        self.query(of, geometries.iter().copied())
    }

    fn query(&self, of: &Inputs, geometries: impl ExactSizeIterator<Item = Geometry>) -> [u64; 3] {
        self.counts.asked.fetch_add(1, Relaxed);
        with_prebuild(geometries, |all| {
            let count = if of.kind == TOP { of.count } else { all.len() as u32 };
            ask(&self.device, &inputs(of.kind, of.wanted(), count, ALIGN, all))
        })
    }

    /// The same for a description of the engine's. Convert it directly, without saving a copy for a later build.
    ///
    /// # Safety
    /// It and its geometries are alive for the call.
    pub(crate) unsafe fn sizes_of(&self, description: usize) -> [u64; 3] {
        // SAFETY: the caller's. The query consumes the descriptions before returning.
        unsafe {
            let of = get::<Inputs>(description);
            self.query(&of, of.geometry_indices().map(|i| of.geometry(i)))
        }
    }

    /// Memory for a structure: its address.
    pub(crate) fn take(&self, bytes: u64) -> Option<u64> {
        self.take_for(bytes, None)
    }

    pub(super) fn take_for(&self, bytes: u64, file: Option<FileOwner>) -> Option<u64> {
        match self.structures.take(bytes) {
            Ok(at) => {
                let generation = self.counts.taken.fetch_add(1, Relaxed);
                self.notes("taken", at, bytes);
                {
                    let mut taken = self.taken_write();
                    taken.insert(at, Taken { generation, len: bytes, file, ..Default::default() });
                    self.generation.fetch_add(1, Release);
                }
                Some(self.structures.va + at)
            }
            Err(_) => {
                self.counts.refused.fetch_add(1, Relaxed);
                None
            }
        }
    }

    /// A stretch the engine deals out by itself: memory comes behind the pieces.
    pub(crate) fn take_stretch(&self, bytes: u64) -> Option<u64> {
        let at = self.structures.take_bare(bytes)?;
        self.reservations().stretches.push((at, bytes));
        Some(self.structures.va + at)
    }

    /// The engine dealt out a piece of its stretch. `false`: there is no memory for it.
    pub(crate) fn piece(&self, address: u64, bytes: u64) -> bool {
        if !self.holds(address) || bytes == 0 {
            return false;
        }
        let at = address - self.structures.va;
        let mut held = self.reservations();
        if !at.is_multiple_of(ALIGN) || !held.stretches.iter().any(|&(base, len)| bytes <= len && at.wrapping_sub(base) <= len - bytes) {
            return false;
        }
        // Only the last piece beginning before the new end can overlap. The engine may replace a piece at its own start.
        let end = at + bytes;
        if held.live.range(..end).next_back().is_some_and(|(&start, &until)| start != at && at < until)
            || held.pieces.iter().any(|(range, list)| at < range.end && range.start < end && list.strong_count() != 0)
            || self.structures.back(at, bytes).is_err()
        {
            self.counts.refused.fetch_add(1, Relaxed);
            return false;
        }
        let generation = self.counts.taken.fetch_add(1, Relaxed);
        self.notes("dealt out", at, bytes);
        held.live.insert(at, end);
        let mut taken = self.taken_write();
        let before = taken.insert(at, Taken { generation, len: bytes, dealt: true, ..Default::default() });
        self.generation.fetch_add(1, Release);
        // (One that began there and that nobody told us the end of.)
        if let Some(t) = before {
            self.leaves(at, &t, self.frame.load(Relaxed));
        }
        true
    }

    /// The engine gives an address back (`why`: for whoever looks at it later). `true`: it was ours to deal out, and nobody else has to hear
    /// of it.
    pub(crate) fn given_back(&self, address: u64, why: &'static str) -> bool {
        self.release(address, why, false)
    }

    /// Both file callbacks carry only an address. As with heap frees, the engine must finish them before the delay for reuse expires.
    pub(super) fn file_back(&self, address: u64, why: &'static str) -> bool {
        self.release(address, why, true)
    }

    fn release(&self, address: u64, why: &'static str, file: bool) -> bool {
        if !self.holds(address) {
            return false;
        }
        let at = address - self.structures.va;
        // The first piece and its stretch have the same address. Serialize the decision with piece(), in the same lock order.
        let mut held = (!file).then(|| self.reservations());
        // A stale callback must neither retire a different kind of allocation nor pass a GPU address to the engine.
        let mut taken = self.taken_write();
        let now = self.frame.load(Relaxed);
        if let std::collections::hash_map::Entry::Occupied(entry) = taken.entry(at) {
            if entry.get().file.is_some() != file {
                return true;
            }
            let t = entry.remove();
            self.generation.fetch_add(1, Release);
            if t.dealt {
                held.as_mut().expect("arena release").live.remove(&at);
            }
            self.notes(why, at, 0);
            if let Some(owner) = t.file {
                self.file_event(why, owner, 0, address);
            }
            self.leaves(at, &t, now);
            return !t.dealt;
        }
        let Some(mut held) = held else { return true };
        let stretches = &mut held.stretches;
        if let Some(i) = stretches.iter().position(|s| s.0 == at) {
            self.notes(why, at, 0);
            let (at, bytes) = stretches.swap_remove(i);
            for (place, t) in taken.extract_if(|a, _| (at..at + bytes).contains(a)) {
                self.generation.fetch_add(1, Release);
                held.live.remove(&place);
                self.leaves(place, &t, now);
            }
            self.structures.leave_bare(at, bytes, now);
            return true;
        }
        // (A piece nobody told us of is the engine's own to give back.)
        !stretches.iter().any(|&(from, bytes)| (from..from + bytes).contains(&at))
    }

    pub(super) fn file_event(&self, what: &'static str, file: FileOwner, original: u64, to: u64) {
        if to != 0 && self.holds(original) && self.counts.recovered.fetch_add(1, Relaxed) < 6 {
            tracing::info!(
                "PC renderer: reassigned ray destination {original:#x} to {to:#x}, {file:x?}, reserved {:#x}..{:#x}",
                self.structures.va, self.structures.va + SPAN
            );
        }
        let mut files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        if files.len() == 1024 {
            files.pop_front();
        }
        files.push_back(FileEvent { frame: self.frame.load(Relaxed), what, file, original, to });
    }

    /// Sample file and ordinary misses separately. Keep the original aggregate warning comparable across builds.
    pub(super) fn missing(&self, to: u64, file: Option<FileOwner>, top: bool, again: bool) {
        let count = if file.is_some() { &self.counts.missing_files } else { &self.counts.missing_builds };
        if count.fetch_add(1, Relaxed) >= 6 {
            return;
        }
        let start = self.structures.va;
        let live = self.at_for(to, None).map(|t| t.file);
        let reason = match to {
            0 => "null",
            _ if !self.holds(to) => "outside",
            _ if live.is_some() => "different owner",
            _ => "unregistered",
        };
        let files = self.files.lock().unwrap_or_else(|e| e.into_inner());
        let history: Vec<_> = files.iter().rev()
            .filter(|e| e.to == to || e.original == to || file.is_some_and(|f| f.matches(e.file)))
            .take(4)
            .map(|e| (e.frame, e.what, e.file.record, e.file.source, e.original, e.to))
            .collect();
        tracing::info!(
            "PC renderer: missing ray destination {to:#x} ({reason}), frame {}, requested {file:x?}, live {live:x?}, top {top}, update {again}, \
             reserved {start:#x}..{:#x}, recent (frame, event, record, source, original, destination) {history:x?}",
            self.frame.load(Relaxed), start + SPAN
        );
    }

    fn notes(&self, what: &'static str, at: u64, number: u64) {
        if super::listing::follows_rays() {
            self.past.lock().unwrap_or_else(|e| e.into_inner()).push((self.frame.load(Relaxed), what, at, number));
        }
    }

    /// What became of each structure, a line each: the frame, what, its address, and a number (bytes, an entry, flags, or another address).
    pub(super) fn past(&self) -> String {
        let all = self.past.lock().unwrap_or_else(|e| e.into_inner());
        let mut text = format!("now {}\n", self.frame.load(Relaxed));
        all.iter().for_each(|(frame, what, at, number)| text.push_str(&format!("{frame} {what} {:#x} {number:#x}\n", self.structures.va + at)));
        text
    }

    fn leaves(&self, at: u64, t: &Taken, now: u64) {
        self.counts.given_back.fetch_add(1, Relaxed);
        // (From here on no structure of instances is built with it.)
        if let Some(places) = &self.places {
            places.put((at / ALIGN) as u32, NOWHERE);
        }
        if let Some((place, bytes)) = t.beside {
            self.pool.leave(place, bytes, now);
        }
        if t.dealt {
            self.structures.leave_memory(at, t.len, now);
        } else {
            self.structures.leave(at, t.len, now);
        }
    }

    // What the recorder does.

    /// How much memory a structure's address has, and what was built there.
    pub(super) fn at(&self, address: u64) -> Option<(u64, Option<Built>)> {
        self.at_for(address, None).map(|t| (t.len, t.built))
    }

    /// An unpack must still name the exact start allocated to this file's record.
    pub(super) fn at_for(&self, address: u64, file: Option<FileOwner>) -> Option<Taken> {
        if !self.holds(address) {
            return None;
        }
        self.taken_read().get(&(address - self.structures.va))
            .filter(|t| file.is_none_or(|f| t.file.is_some_and(|owner| f.matches(owner))))
            .copied()
    }

    /// Observe both ends of a compaction together so neither can change between the two lookups.
    pub(super) fn endpoints(&self, from: u64, to: u64) -> Option<(Taken, Taken)> {
        let taken = self.taken_read();
        let at = |address: u64| taken.get(&address.wrapping_sub(self.structures.va)).copied();
        Some((at(from)?, at(to)?))
    }

    /// A trace target must be a built top level. A reused address may now hold geometry.
    pub(super) fn traceable(&self, address: u64) -> bool {
        matches!(self.at(address), Some((_, Some(Built { top: true, .. }))))
    }

    /// Where a view of the structure at `address` leads.
    pub(super) fn shown(&self, address: u64) -> u64 {
        if self.traceable(address) { address } else { self.nothing }
    }

    /// Reserve the triangle or instance table without advertising a build that is still in the recorder's batch.
    pub(super) fn prepare(&self, address: u64, target: &Taken, top: bool, beside: u64) -> Option<Taken> {
        let at = address.wrapping_sub(self.structures.va);
        let mut taken = self.taken_write();
        let now = self.frame.load(Relaxed);
        let t = taken.get_mut(&at).filter(|t| *t == target)?;
        let serves = |have: u64| have >= beside && have <= 2 * beside.next_multiple_of(4096);
        if let Some((place, bytes)) = t.beside.filter(|&(_, bytes)| beside == 0 || !serves(bytes)) {
            self.pool.leave(place, bytes, now);
            t.beside = None;
        }
        if t.beside.is_none() && beside != 0 {
            let bytes = if top { beside + beside / 4 } else { beside };
            t.beside = self.pool.take(bytes).ok().map(|place| (place, bytes));
        }
        // A compatible rebuild can keep using the previous structure until the new command is recorded.
        if t.built.is_some_and(|old| old.top != top || target.beside != t.beside) {
            t.built = None;
            self.place_table().put((at / ALIGN) as u32, NOWHERE);
        }
        if t.built != target.built || t.beside != target.beside {
            self.generation.fetch_add(1, Release);
        }
        Some(*t)
    }

    pub(super) fn recording(&self) -> Recording<'_> {
        Recording { rays: self, taken: self.taken_write() }
    }

    /// Record the copy and transfer its triangle data under one lock. Once recorded, a stale copy cannot be cancelled.
    pub(super) fn compact(&self, from: u64, source: &Taken, to: u64, target: &Taken, list: &mut Option<Arc<Compactions>>, record: impl FnOnce()) -> Compaction {
        let [from, to] = [from, to].map(|a| a.wrapping_sub(self.structures.va));
        if from == to {
            return Compaction::Changed;
        }
        // Same lock order as piece() and release().
        let mut held = self.reservations();
        let mut taken = self.taken_write();
        let [Some(src), Some(dst)] = taken.get_disjoint_mut([&from, &to]) else { return Compaction::Changed };
        // All of both: a copy recorded since has taken the triangle data along, and the generation and the build say nothing of that.
        if *src != *source || *dst != *target {
            return Compaction::Changed;
        }
        let Some(built) = src.built else { return Compaction::Changed };
        let allowed = built.flags & ALLOW_COMPACTION != 0 && !built.small;
        if !allowed && built.top {
            return Compaction::NotAllowed;
        }
        let pin = list.get_or_insert_with(Arc::default);
        held.copies.push(PendingCopy {
            list: Arc::downgrade(pin),
            frame: self.frame.load(Relaxed),
            endpoints: [from, to],
            beside: src.beside.map(|(place, _)| place),
        });
        for (at, piece) in [(from, &*src), (to, &*dst)] {
            if piece.dealt {
                held.pieces.push((at..at + piece.len, Arc::downgrade(pin)));
            }
        }
        drop(held);
        if !allowed {
            // The caller records an empty geometry instead. Its destination must stay reserved as well.
            return Compaction::NotAllowed;
        }
        record();
        self.notes("made smaller at", from, self.structures.va + to);
        if let Some((place, bytes)) = dst.beside {
            self.pool.leave(place, bytes, self.frame.load(Relaxed));
        }
        // The first structure's lists still find the triangles where they were.
        dst.beside = src.beside.take();
        dst.built = Some(Built { small: true, ..built });
        let place = dst.beside.map(|(place, _)| place as u32);
        self.place_table().put((to / ALIGN) as u32, built.instance_place(place));
        self.generation.fetch_add(1, Release);
        self.counts.made_small.fetch_add(1, Relaxed);
        Compaction::Copied
    }

    /// For a structure of instances: where in the pool it is said where each one's triangles are.
    #[cfg(test)]
    pub(super) fn beside(&self, address: u64) -> Option<u64> {
        self.taken_read().get(&address.wrapping_sub(self.structures.va))?.beside.map(|(place, _)| place)
    }

    /// How full the engine's own lists for rays were in a frame ([`Counts`]).
    pub(super) fn full(&self, materials: u64, files: [u64; 2], bytes: [u64; 2]) {
        let c = &self.counts;
        c.materials.fetch_max(materials, Relaxed);
        c.files_new.fetch_max(files[0], Relaxed);
        c.files_full.fetch_add(u64::from(files[0] != 0 && files[0] >= files[1]), Relaxed);
        c.counted.fetch_max(bytes[0], Relaxed);
        c.allowed.store(bytes[1], Relaxed);
    }

    pub(super) fn retire_unmapped(&self, idle: impl Fn() -> bool) {
        self.structures.retire_unmapped(&idle);
        self.pool.retire_unmapped(idle);
    }

    pub(super) fn frame(&self) {
        let mut held = self.reservations();
        let now = self.frame.fetch_add(1, Relaxed) + 1;
        held.pieces.retain(|(_, list)| list.strong_count() != 0);
        // Only lists that outlive Ends' timeout can still be in flight when their field allocations are due.
        // Keep those ranges alone so an abandoned list cannot starve the rest of the renderer.
        let (mut structures, mut pool) = (Vec::new(), Vec::new());
        held.copies.retain(|copy| {
            if copy.list.strong_count() == 0 {
                return false;
            }
            if copy.frame + super::field::FRAMES <= now {
                structures.extend(copy.endpoints);
                pool.extend(copy.beside);
            }
            true
        });
        drop(held);
        self.structures.frame_keeping(now, &structures);
        self.pool.frame_keeping(now, &pool);
    }

    /// The buffers programs look a hit's triangle up in, for files: what their names end in, and the bytes that are used.
    pub(super) fn all(&self) -> [(&'static str, &ID3D12Resource, u64); 2] {
        let places = self.place_table();
        [("-corners.bin", self.pool.resource(), self.pool.end()), ("-places.bin", &places.resource, places.bytes)]
    }

    /// Every structure in a line: its address, how much memory it has, what it was built as, and what is kept beside it.
    pub(super) fn text(&self) -> String {
        let mut lines: Vec<(u64, Taken)> = self.taken_read().iter().map(|(&at, &t)| (at, t)).collect();
        lines.sort_unstable_by_key(|(at, _)| *at);
        let mut text = format!("from {:#x}\n", self.structures.va);
        for (at, t) in lines {
            let built = t.built.map_or("not built".into(), |b| format!("flags {:#x}{}", b.flags, if b.small { " made smaller" } else { "" }));
            let beside = t.beside.map_or("nothing beside".into(), |(place, bytes)| format!("beside {place:#x}+{bytes:#x}"));
            text.push_str(&format!("{:#x} {:#x} {built} {beside}\n", self.structures.va + at, t.len));
        }
        text
    }

    /// VODKA Continued, 2026-12-28. Physical backing of both ray tracing fields for the HUD.
    pub(super) fn local_bytes(&self) -> u64 {
        self.structures.allocated() + self.pool.allocated()
    }

    /// The counters in one line.
    pub(crate) fn line(&self) -> String {
        let c = &self.counts;
        let n = |v: &AtomicU64| v.load(Relaxed);
        let (mut alive, mut pieces, mut built) = (0u64, 0u64, 0u64);
        for t in self.taken_read().values() {
            alive += 1;
            pieces += if t.dealt { t.len } else { 0 };
            built += u64::from(t.built.is_some());
        }
        let stretch: u64 = self.reservations().stretches.iter().map(|s| s.1).sum();
        let ((taken, memory), (kept, pool)) = (self.structures.bytes(), self.pool.bytes());
        format!(
            "structures: {} built ({} of the game's files, {} in place of an update), {} brought up to date, {} of instances ({} instances), {} made smaller; {} buffers unpacked, \
             {} triangles kept; {alive} there ({built} built), {} MiB in pieces of the engine's {} MiB, {} MiB in all with {} MiB of memory, triangles beside them {} of {} MiB; \
             {} sizes asked, {} taken, {} given back, {} without memory; missing ray destinations: {} file, {} other; {} reassigned; at most in a frame since the last line: \
             {} materials (16384 fit), {} new of files; {} frames with as many new ones as may be; {} of the engine's {} MiB counted",
            n(&c.built),
            n(&c.of_files),
            n(&c.anew),
            n(&c.updated),
            n(&c.of_instances),
            n(&c.instances),
            n(&c.made_small),
            n(&c.unpacked),
            n(&c.triangles),
            pieces >> 20,
            stretch >> 20,
            taken >> 20,
            memory >> 20,
            kept >> 20,
            pool >> 20,
            n(&c.asked),
            n(&c.taken),
            n(&c.given_back),
            n(&c.refused),
            n(&c.missing_files),
            n(&c.missing_builds),
            n(&c.recovered),
            c.materials.swap(0, Relaxed),
            c.files_new.swap(0, Relaxed),
            n(&c.files_full),
            c.counted.swap(0, Relaxed) >> 20,
            n(&c.allowed) >> 20
        )
    }
}

/// Who made the card. (NVIDIA's driver may stop for good where a structure that can be made smaller is brought up to date as one.)
fn vendor(device: &ID3D12Device) -> Option<u32> {
    // SAFETY: plain queries.
    unsafe {
        let of = |f: IDXGIFactory4| f.EnumAdapterByLuid::<IDXGIAdapter1>(device.GetAdapterLuid())?.GetDesc1();
        CreateDXGIFactory1().and_then(of).ok().map(|d| d.VendorId)
    }
}

/// Builds a structure without instances, and waits for it: its address.
fn empty(device: &ID3D12Device, own: &ID3D12Device5, queue: &ID3D12CommandQueue, structures: &Field, mapper: &Mapper) -> Result<u64, String> {
    let of = inputs(TOP, FAST_TRACE, 0, 0, &[]);
    let [bytes, notes, _] = ask(own, &of);
    let at = structures.va + structures.take(bytes)?;
    let scratch = own_buffer(device, notes)?;
    // SAFETY: a list of our own with one build into memory of ours, run to its end before anything of it goes.
    unsafe {
        let allocator: ID3D12CommandAllocator = device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).map_err(err("an allocator"))?;
        let list: ID3D12GraphicsCommandList7 = device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).map_err(err("a list"))?;
        let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
            DestAccelerationStructureData: at,
            Inputs: of,
            SourceAccelerationStructureData: 0,
            ScratchAccelerationStructureData: scratch.GetGPUVirtualAddress(),
        };
        list.BuildRaytracingAccelerationStructure(&desc, None);
        list.Close().map_err(err("the empty structure's list"))?;
        mapper.before(queue)?;
        queue.ExecuteCommandLists(&[Some(list.cast().map_err(err("a list"))?)]);
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).map_err(err("a fence"))?;
        queue.Signal(&fence, 1).map_err(err("a signal"))?;
        fence.SetEventOnCompletion(1, Default::default()).map_err(err("a wait"))?;
        device.GetDeviceRemovedReason().map_err(err("the card, after an empty structure"))?;
    }
    Ok(at)
}

#[cfg(test)]
#[path = "rays_tests.rs"]
mod tests;

#[cfg(test)]
mod opacity_tests {
    use super::*;

    #[test]
    fn force_opaque_requires_an_explicit_opt_in() {
        for value in ["1", "true", "yes", "on", "TrUe", "YES", " On "] {
            assert!(parse_force_opaque(Some(value)));
        }
        for value in [None, Some("0"), Some("false"), Some(""), Some("off"), Some("2")] {
            assert!(!parse_force_opaque(value));
        }
    }

    #[test]
    fn triangle_opacity_preserves_the_other_geometry_flag() {
        for flags in 0..8u64 {
            let mut triangles = tests::triangles([0, FLOATS_3], [0, 3], 0, ALIGN, 12);
            triangles.0[0] = flags << 32;
            let describe = |opaque| triangles.for_card_with_opacity([0, 0, ALIGN], opaque);
            let stock = flags as i32 & 3;
            assert_eq!(describe(false).Flags.0, stock);
            assert_eq!(describe(true).Flags.0, stock | 1);
        }
    }

    #[test]
    fn prebuild_and_build_agree_on_triangle_opacity() {
        let mut triangles = tests::triangles([0, FLOATS_3], [0, 3], 0, 2 * ALIGN, 12);
        triangles.0[0] = 2 << 32;
        let requested = parse_force_opaque(std::env::var("LARP_RT_FORCE_OPAQUE").ok().as_deref());
        let build = triangles.for_card([0, 0, triangles.corners_at()]);
        assert_eq!(build.Flags.0, if requested { 3 } else { 2 });
        with_prebuild([triangles].into_iter(), |all| assert_eq!(all[0].Flags, build.Flags));
    }

    #[test]
    fn force_opaque_leaves_boxes_alone() {
        for flags in 0..4u64 {
            let boxes = Geometry([1 | (flags << 32), 2, ALIGN, 24, 0, 0, 0]);
            for opaque in [false, true] {
                let desc = boxes.for_card_with_opacity([0, 0, ALIGN], opaque);
                assert_eq!(desc.Type, D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS);
                assert_eq!(desc.Flags.0, flags as i32);
            }
        }
    }
}
