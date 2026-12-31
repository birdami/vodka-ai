// VODKA Continued, 2026-12-30. The full-resolution water resolve of crates/larp-gpu/src/draw/water.rs, for Native.
// Adapted from Nerr/larp-nerr f73e22b via aqu1nex (VODKA #533), GPL-3.0-or-later.
// SPDX-License-Identifier: GPL-3.0-or-later
//! The water's reflections at full detail (Ultra global illumination, or `full_reflections`).
//!
//! `CS_TemporalResolve2_Water` puts the traced reflections together for the water to show. The title keeps two records of
//! how many groups that takes, one for reflections traced at half the size and one, 64 bytes before it, for the full size.
//! It names the first even when only the second has been filled. The program then runs for no group at all, and the water
//! has no reflections to show. Its shader is already corrected for the full size (larp-shader, by_hash/code.rs).
use std::sync::OnceLock;

use super::*;

/// `CS_TemporalResolve2_Water`.
const RESOLVE: u64 = 0x9a33_a94e_2820_9a2f;
/// The full size's record lies so many bytes before the half size's.
const RECORD_DISTANCE: u64 = 64;
/// D3D12 runs no more groups than these in one dimension.
const GROUPS: u64 = 65_535;
/// Parts of that size run in one call of ours. Sixteen of them are enough for a picture of 8192x4096 traced in full.
const MOST_PARTS: u64 = 16;
/// Table and entry (32 bytes each) of the traced reflections, which are read, and of the pictures that are written: the
/// program chooses one of the two by its constants, and they have one size.
///
/// The plan does not list the two: one store serves both, and only a view with a register of its own is listed. The
/// entries are this very program's ([`RESOLVE`]), so they are read whether listed or not.
const TRACED: (u8, u32) = (1, 104 / 8);
const WRITTEN: [(u8, u32); 2] = [(1, 128 / 8), (1, 144 / 8)];

type Extent = (u32, u32);
/// Traced size, written size, a full-size record in place, full-size resolve run, parts it takes (0 for none).
type Layout = (Option<Extent>, Option<Extent>, bool, bool, u64);

/// How a full-detail water resolve goes to the card.
pub(super) enum Call {
    /// The title's record of the full size, at this address.
    Record(u64),
    /// Parts built on the card from the full-size record at this address, `count` records of 12 bytes read.
    Parts(u64, u64),
}

/// Outcome of trying to run a water resolve in parts.
pub(super) enum Split {
    /// Nothing of ours was recorded; the caller may run the title's own record instead.
    Skipped,
    /// The parts are recorded on the list.
    Ran,
    /// The split pass ran but the water's bindings could not be set again; do not run another record after it.
    Failed,
}

/// Upper bound of part counts for a grid of `total` groups (`part` runs groups `part * GROUPS` onwards, so whatever
/// count the card holds in the full record, every group runs once if the full record does not pass the grid's own
/// count: the active tiles cannot be more than the tiles of the grid). Empty when `total` is zero or beyond capacity.
fn part_counts(total: u64) -> Vec<u32> {
    if total == 0 || total > GROUPS * MOST_PARTS {
        return Vec::new();
    }
    (0..total.div_ceil(GROUPS)).map(|p| (total - p * GROUPS).min(GROUPS) as u32).collect()
}

/// Where the program's first-group word stands in root constants: (root parameter, dword in the block).
fn split_words_in(words: Option<&crate::render::plan::Words>) -> Option<(u32, u32)> {
    let w = words?;
    let crate::render::plan::WordsAt::Constants { param } = w.at else { return None };
    let index = w
        .from
        .iter()
        .find_map(|&(i, from)| (from == crate::render::plan::Source::FirstGroupX).then_some(i))?;
    (index < w.count && index < 64).then_some((param, index))
}

fn split_words(made: &Made) -> Option<(u32, u32)> {
    split_words_in(made.plan.stages.iter().find_map(|s| s.words.as_ref()))
}

#[derive(Clone)]
struct SplitPipe {
    root: ID3D12RootSignature,
    state: ID3D12PipelineState,
}

fn split_pipe(device: &ID3D12Device) -> Result<SplitPipe, String> {
    static PIPE: OnceLock<Option<SplitPipe>> = OnceLock::new();
    let cached = PIPE.get_or_init(|| {
        let made = || -> Result<SplitPipe, String> {
            let code = include_bytes!(concat!(env!("OUT_DIR"), "/water_split.dxil"));
            // SAFETY: the shader embeds its signature in its DXIL container.
            unsafe {
                let root: ID3D12RootSignature = device.CreateRootSignature(0, code).map_err(crate::d3d::err("water split signature"))?;
                let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                };
                let state = device.CreateComputePipelineState(&desc).map_err(crate::d3d::err("water split pipeline"))?;
                Ok(SplitPipe { root, state })
            }
        };
        made().ok()
    });
    cached.clone().ok_or_else(|| "the water's split pipeline could not be made".to_string())
}

fn transition(resource: &ID3D12Resource, from: D3D12_RESOURCE_STATES, to: D3D12_RESOURCE_STATES) -> D3D12_RESOURCE_BARRIER {
    D3D12_RESOURCE_BARRIER {
        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
        Anonymous: D3D12_RESOURCE_BARRIER_0 {
            Transition: std::mem::ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                pResource: std::mem::ManuallyDrop::new(Some(resource.clone())),
                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                StateBefore: from,
                StateAfter: to,
            }),
        },
    }
}

/// Records on `list` the compute pass that reads the full-size record's group words at `src_va` and writes part
/// records into `dst` (created in `COMMON`, left in `INDIRECT_ARGUMENT`), ready for `ExecuteIndirect`.
///
/// # Safety
/// `src_va` is readable for 12 bytes by a shader and `dst` is a default-heap buffer of `MOST_PARTS * 12` bytes.
unsafe fn record_split_shader(list: &ID3D12GraphicsCommandList7, sp: &SplitPipe, src_va: u64, dst: &ID3D12Resource) {
    unsafe {
        let to_uav = transition(dst, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS);
        list.ResourceBarrier(&[to_uav]);
        list.SetComputeRootSignature(&sp.root);
        list.SetPipelineState(&sp.state);
        let words = [GROUPS as u32, MOST_PARTS as u32, 0, 0];
        list.SetComputeRoot32BitConstants(0, 4, words.as_ptr().cast(), 0);
        list.SetComputeRootShaderResourceView(1, src_va);
        list.SetComputeRootUnorderedAccessView(2, dst.GetGPUVirtualAddress());
        list.Dispatch(1, 1, 1);
        let to_args = transition(dst, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT);
        list.ResourceBarrier(&[to_args]);
    }
}
/// Three numbers of groups.
const RECORD_BYTES: u64 = 12;

/// The size of the level a view shows, if it is of a flat texture. `shape` and `view` are D3D12's descriptions as words.
fn level(shape: &[u32; 14], view: Option<&[u32; 10]>, write: bool) -> Option<Extent> {
    const RESOURCE_2D: u32 = 3;
    const VIEW_2D: u32 = 4;
    if shape[0] != RESOURCE_2D || shape[5] != 0 || shape[4] == 0 || shape[6] == 0 {
        return None;
    }
    let mip = match view {
        None => 0,
        Some(v) if v[1] == VIEW_2D => v[if write { 2 } else { 4 }],
        Some(_) => return None,
    };
    // (No count at all stands for every level there can be.)
    let levels = shape[7] >> 16;
    if levels != 0 && mip >= levels {
        return None;
    }
    let of = |n: u32| n.checked_shr(mip).map(|n| n.max(1));
    Some((of(shape[4])?, of(shape[6])?))
}

fn extent(says: Says, write: bool) -> Option<Extent> {
    let texture = |name: Name| match name.what()? {
        What::Texture { desc, .. } => Some(desc),
        What::Buffer { .. } => None,
    };
    match says {
        Says::Shader { resource, desc } if !write => {
            level(&texture(resource)?, desc.as_ref(), write)
        }
        Says::Unordered { resource, desc } if write => {
            level(&texture(resource)?, desc.as_ref(), write)
        }
        Says::Placed {
            unordered,
            resource,
            desc,
        } if unordered == write => level(&resource, Some(desc[..10].try_into().ok()?), write),
        _ => None,
    }
}

/// Four groups of 8x8 for each tile of 16x16.
fn groups((width, height): Extent) -> u64 {
    u64::from(width.div_ceil(16)) * u64::from(height.div_ceil(16)) * 4
}

/// Where the record of the full size is, if the reflections were traced at the size they are written in. `None` as well if
/// it would lie before the buffer the engine named.
fn full_record(record: Record, traced: Extent, written: Extent) -> Option<u64> {
    let at = record.address.checked_sub(RECORD_DISTANCE)?;
    let inside = record.offset.is_none_or(|offset| u64::from(offset) >= RECORD_DISTANCE);
    (traced == written && inside && at != 0 && at.is_multiple_of(4)).then_some(at)
}

/// Whether nobody has told of this layout yet. No more are told of than there is room for.
fn first(seen: &[OnceLock<Layout>], layout: Layout) -> bool {
    for slot in seen {
        let mut new = false;
        let saved = slot.get_or_init(|| {
            new = true;
            layout
        });
        if *saved == layout {
            return new;
        }
    }
    false
}

impl Recorder {
    /// How to run instead of `record`, or `None`: `record` is right as it is, or the full-size record cannot be used.
    ///
    /// # Safety
    /// See [`Self::begin`]; `made`'s arguments were bound just now.
    pub(super) unsafe fn water_record(
        &mut self,
        pipe: Pipe,
        made: &Made,
        record: Record,
    ) -> Option<Call> {
        if made.compute_hash() != Some(RESOLVE) {
            return None;
        }
        // SAFETY: the caller's.
        let (roots, traced, written) = unsafe {
            let roots = pipe.roots(self.ctx)?;
            let traced = self.water_extent(&roots, TRACED, false);
            let written = match self.water_extent(&roots, WRITTEN[0], true) {
                None => self.water_extent(&roots, WRITTEN[1], true),
                size => size,
            };
            (roots, traced, written)
        };
        let record = Record {
            address: self.r.space.title_address(record.address),
            ..record
        };
        let candidate = traced
            .zip(written)
            .and_then(|(traced, written)| full_record(record, traced, written))
            .filter(|&at| self.can_dispatch_by(at, record));
        let total = written.map(groups);
        let fits = total.is_some_and(|g| g <= GROUPS);
        let selected = candidate.filter(|_| fits);
        // A large grid takes several dispatches of at most GROUPS groups in x through the program's first-group word.
        let supported = split_words(made).is_some();
        let parts = candidate
            .filter(|_| supported)
            .and_then(|_| total)
            .filter(|_| !fits)
            .map_or(0, |g| part_counts(g).len() as u64);
        let part_at = candidate.filter(|_| parts > 0);
        static SEEN: [OnceLock<Layout>; 16] = [const { OnceLock::new() }; 16];
        if first(
            &SEEN,
            (traced, written, candidate.is_some(), selected.is_some() || parts > 0, parts),
        ) {
            tracing::info!(
                ?traced,
                ?written,
                candidate = candidate.is_some(),
                full_record = selected.is_some() || parts > 0,
                fits,
                parts,
                offset = ?record.offset,
                "water reflections: temporal resolve"
            );
            if traced.is_none() || written.is_none() {
                let bound = [TRACED, WRITTEN[0], WRITTEN[1]].map(|(slot, entry)| {
                    // SAFETY: the caller's.
                    let says = unsafe { self.of_entry(1, &roots, slot, entry) };
                    format!("{slot}.{entry}={says}")
                });
                tracing::info!(?bound, "water reflections: what is bound instead");
            }
        }
        if traced.is_none() || written.is_none() {
            self.r
                .why("the water's reflections, whose sizes could not be read");
        }
        if candidate.is_some() && !fits && parts == 0 {
            if supported {
                self.r.why(
                    "the water's reflections at a size that takes more groups than one dispatch has",
                );
            } else {
                self.r.why(
                    "the water's reflections at a size that cannot be split in this program's layout",
                );
            }
        }
        if let Some(at) = selected {
            return Some(Call::Record(at));
        }
        part_at.map(|at| Call::Parts(at, parts))
    }

    /// Runs the full-size record at `at` in `parts` parts of at most [`GROUPS`] groups in x, with group counts worked out
    /// on the card from the record itself and each part's first-group word set to `part * GROUPS`. Leaves the program's
    /// words as `stage` set them.
    pub(super) fn water_parts(
        &mut self,
        pipe: Pipe,
        made: &Made,
        state: Option<&PipelineState>,
        at: u64,
        parts: u64,
    ) -> Split {
        let Some((param, index)) = split_words(made) else { return Split::Skipped };
        if parts == 0 || parts > MOST_PARTS {
            return Split::Skipped;
        }
        let Ok(sp) = split_pipe(&self.r.device) else { return Split::Skipped };
        let Ok(dst) = crate::render::sheet::buffer(&self.r.device, MOST_PARTS * 12, D3D12_HEAP_TYPE_DEFAULT) else {
            return Split::Skipped;
        };
        let src_va = self.r.space.va(at);
        if src_va == 0 {
            return Split::Skipped;
        }
        // SAFETY: `dst` is a fresh buffer in COMMON of MOST_PARTS * 12 bytes; `src_va` has memory behind it.
        unsafe { record_split_shader(commands(&self.open), &sp, src_va, &dst) };
        // Keep the part records until every list of this recorder that runs them is through on the card.
        if let Some(open) = &mut self.open {
            open.retain(dst.clone());
        }
        // The split pass bound its own signature and pipeline; have `arguments` bind the water's all anew.
        let n = usize::from(pipe != Pipe::Graphics);
        self.state = 0;
        self.sets[n].anew(0);
        // SAFETY: as in `dispatch` for these very `made` and `state`.
        if !unsafe { self.arguments(pipe, made, state, 0) } {
            self.r.why("the water's bindings after splitting its reflections");
            return Split::Failed;
        }
        let r = self.r.clone();
        // SAFETY: a list that is open, the water's own signature and words set, part records in INDIRECT_ARGUMENT.
        unsafe {
            let list = commands(&self.open);
            for p in 0..parts {
                let base = (p * GROUPS) as u32;
                list.SetComputeRoot32BitConstants(param, 1, (&base as *const u32).cast(), index);
                list.ExecuteIndirect(&r.signatures[2], 1, &dst, p * 12, None, 0);
            }
            // `stage` set FirstGroupX to zero and Set remembers those words: put zero back so both agree.
            let zero: u32 = 0;
            list.SetComputeRoot32BitConstants(param, 1, (&zero as *const u32).cast(), index);
        }
        self.tally.indirect += parts;
        Split::Ran
    }

    /// Whether the record at `at` may stand in for `record`: it has memory, and is in the same buffer. Where the engine
    /// named only an address, that is the card's buffer: nothing says where the engine's own begins in it.
    fn can_dispatch_by(&self, at: u64, record: Record) -> bool {
        const WHO: &str = "arguments of the card's";
        let space = &self.r.space;
        self.reach(WHO, record.address, RECORD_BYTES);
        if record.offset.is_some() {
            self.reach(WHO, at, RECORD_BYTES);
            return space.backed(at, RECORD_BYTES);
        }
        space.in_one_buffer(at, record.address, RECORD_BYTES)
    }

    /// # Safety
    /// As [`Self::water_record`].
    unsafe fn water_extent(
        &mut self,
        roots: &Roots,
        (slot, entry): (u8, u32),
        write: bool,
    ) -> Option<Extent> {
        let table = roots.table_at(slot)?;
        // SAFETY: the tables bound just now, and a record of the engine's in one of them.
        unsafe {
            let record = self.cell(1, table, entry).record;
            if record == 0 {
                return None;
            }
            extent(self.r.views.read(record)?, write)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texture(width: u32, height: u32) -> [u32; 14] {
        let mut shape = [0; 14];
        (shape[0], shape[4], shape[6], shape[7]) = (3, width, height, 1 | 4 << 16);
        shape
    }

    #[test]
    fn a_view_shows_the_size_of_its_own_level() {
        let shape = texture(1120, 624);
        assert_eq!(level(&shape, None, false), Some((1120, 624)));
        for write in [false, true] {
            let mut view = [0; 10];
            view[1] = 4;
            assert_eq!(level(&shape, Some(&view), write), Some((1120, 624)));
            view[if write { 2 } else { 4 }] = 1;
            assert_eq!(level(&shape, Some(&view), write), Some((560, 312)));
            for missing in [4, 32] {
                view[if write { 2 } else { 4 }] = missing;
                assert_eq!(level(&shape, Some(&view), write), None);
            }
            view[1] = 5;
            assert_eq!(level(&shape, Some(&view), write), None);
        }
        assert_eq!(level(&[0; 14], None, false), None);
    }

    #[test]
    fn a_placed_texture_is_read_only_as_what_it_is_bound_as() {
        let mut desc = [0; 16];
        desc[1] = 4;
        let says = |unordered| Says::Placed {
            unordered,
            resource: texture(960, 544),
            desc,
        };
        for write in [false, true] {
            assert_eq!(extent(says(write), write), Some((960, 544)));
            assert_eq!(extent(says(!write), write), None);
        }
        assert_eq!(
            extent(
                Says::Constant {
                    address: 1,
                    size: 1
                },
                false
            ),
            None
        );
    }

    #[test]
    fn only_the_full_size_takes_the_record_in_front() {
        let full = (1120, 624);
        let at = |address, offset| Record { address, offset };
        assert_eq!(full_record(at(4096 + 64, None), full, full), Some(4096));
        for traced in [(560, 312), (560, 624), (1120, 312)] {
            assert_eq!(full_record(at(4096 + 64, None), traced, full), None);
        }
        for address in [0, 63, 64, 4096 + 65] {
            assert_eq!(full_record(at(address, None), full, full), None);
        }
    }

    #[test]
    fn the_record_in_front_belongs_to_the_buffer_the_engine_named() {
        let full = (1120, 624);
        for (offset, record) in [(0, None), (32, None), (60, None), (64, Some(4096)), (128, Some(4160))] {
            let named = Record {
                address: 4096 + u64::from(offset),
                offset: Some(offset),
            };
            assert_eq!(full_record(named, full, full), record, "{offset}");
        }
    }

    #[test]
    fn one_dispatch_has_room_for_every_size_up_to_1440p() {
        for size in [(960, 544), (1120, 624), (1920, 1080), (2560, 1440)] {
            assert!(groups(size) <= GROUPS, "{size:?}");
        }
        assert!(groups((127 * 16, 129 * 16)) <= GROUPS);
        assert!(groups((2048, 2048)) > GROUPS);
        assert!(groups((3840, 2160)) > GROUPS);
    }

    #[test]
    fn each_layout_is_told_of_once() {
        let seen = [const { OnceLock::new() }; 4];
        let (half, full) = (Some((560, 312)), Some((1120, 624)));
        assert!(first(&seen, (half, full, false, false, 0)));
        assert!(!first(&seen, (half, full, false, false, 0)));
        assert!(first(&seen, (full, full, true, true, 0)));
        assert!(first(&seen, (full, full, true, true, 2)));
        assert!(!first(&seen, (full, full, true, true, 2)));
        assert!(!first(&seen, (half, full, false, false, 0)));
    }

    #[test]
    fn part_ranges_visit_each_group_and_quarter_once_at_large_sizes() {
        assert!(part_counts(0).is_empty());
        assert_eq!(part_counts(GROUPS + 1), [GROUPS as u32, 1]);
        assert!(part_counts(GROUPS * MOST_PARTS + 1).is_empty());
        for (size, want_parts) in [((2960, 1664), 2), ((3840, 2160), 2), ((7680, 4320), 8)] {
            let total = groups(size);
            assert_eq!(part_counts(total).len() as u64, want_parts, "{size:?}");
            assert!(total <= GROUPS * MOST_PARTS);
            let tiles = (total.div_ceil(4)) as usize;
            let mut seen = vec![0u8; tiles];
            for p in 0..total.div_ceil(GROUPS) {
                let base = p * GROUPS;
                let g = (total - base).min(GROUPS);
                for local in 0..g {
                    let group = base + local;
                    let mask = &mut seen[(group >> 2) as usize];
                    let quarter = 1 << (group & 3);
                    assert_eq!(*mask & quarter, 0, "{size:?} group {group}");
                    *mask |= quarter;
                }
            }
            assert!(seen.iter().all(|&m| m == 0xf), "{size:?}");
        }
    }

    #[test]
    fn split_words_preflight_accepts_root_constants_with_first_group() {
        let good = crate::render::plan::Words {
            at: WordsAt::Constants { param: 5 },
            count: 8,
            from: vec![(0, Source::Zero), (3, Source::FirstGroupX)],
        };
        assert_eq!(split_words_in(Some(&good)), Some((5, 3)));
        let view = crate::render::plan::Words {
            at: WordsAt::View { param: 5 },
            ..good.clone()
        };
        assert_eq!(split_words_in(Some(&view)), None);
        let no_first = crate::render::plan::Words {
            from: vec![(0, Source::Zero)],
            ..good
        };
        assert_eq!(split_words_in(Some(&no_first)), None);
        assert_eq!(split_words_in(None), None);
    }

    #[test]
    fn split_shader_and_indirect_parts_follow_the_card_count_not_the_grid() {
        use crate::render::testgpu::{Gpu, committed};
        use windows::Win32::Graphics::Direct3D::ID3DBlob;

        let _card_test = crate::d3d::tests::one_at_a_time();
        let Some(gpu) = Gpu::get() else { return };
        let d = &gpu.device;
        let sp = split_pipe(d).expect("split pipeline");

        let params = [
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS { ShaderRegister: 0, RegisterSpace: 0, Num32BitValues: 4 },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_UAV,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Descriptor: D3D12_ROOT_DESCRIPTOR { ShaderRegister: 0, RegisterSpace: 0 },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let desc = D3D12_ROOT_SIGNATURE_DESC {
            NumParameters: params.len() as u32,
            pParameters: params.as_ptr(),
            ..Default::default()
        };
        let src = "cbuffer B : register(b0) { uint pad0; uint first; };\n\
                   RWByteAddressBuffer o : register(u0);\n\
                   [numthreads(64, 1, 1)] void main(uint3 tid : SV_GroupThreadID, uint3 gid : SV_GroupID) {\n\
                       uint g = first + gid.x;\n\
                       o.Store((g * 64u + tid.x) * 4u, g);\n\
                   }";
        let dir = std::env::temp_dir();
        let hlsl = dir.join("water_parts_test.hlsl");
        let dxil = dir.join("water_parts_test.dxil");
        std::fs::write(&hlsl, src).unwrap();
        let dxc = std::env::var_os("DXC").or_else(|| option_env!("DXC").map(std::ffi::OsString::from)).unwrap_or_else(|| "dxc".into());
        let run = std::process::Command::new(&dxc)
            .args(["-T", "cs_6_0", "-E", "main", "-Fo"])
            .arg(&dxil)
            .arg(&hlsl)
            .output()
            .unwrap_or_else(|e| panic!("run dxc {dxc:?} for {hlsl:?}: {e:?}"));
        assert!(run.status.success(), "{}", String::from_utf8_lossy(&run.stderr));
        let code = std::fs::read(&dxil).unwrap();
        let _ = std::fs::remove_file(&hlsl);
        let _ = std::fs::remove_file(&dxil);

        let grid = groups((2960, 1664));
        assert!(grid > GROUPS && grid < 2 * GROUPS);
        let out_bytes = grid * 64 * 4;
        let mut blob: Option<ID3DBlob> = None;
        unsafe {
            D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut blob, None).unwrap();
            let blob = blob.unwrap();
            let root: ID3D12RootSignature = d
                .CreateRootSignature(0, std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()))
                .unwrap();
            let mut pso_desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::ManuallyDrop::new(Some(root.clone())),
                CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                ..Default::default()
            };
            let pso: ID3D12PipelineState = d.CreateComputePipelineState(&pso_desc).unwrap();
            std::mem::ManuallyDrop::drop(&mut pso_desc.pRootSignature);

            let a0 = D3D12_INDIRECT_ARGUMENT_DESC { Type: D3D12_INDIRECT_ARGUMENT_TYPE_DISPATCH, ..Default::default() };
            let sig_desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: 12,
                NumArgumentDescs: 1,
                pArgumentDescs: (&a0 as *const _),
                NodeMask: 0,
            };
            let mut sig: Option<ID3D12CommandSignature> = None;
            d.CreateCommandSignature(&sig_desc, None::<&ID3D12RootSignature>, &mut sig).unwrap();
            let sig = sig.unwrap();

            // The CPU grid estimates 76,960 groups; the card's record actually holds smaller/unaligned counts.
            for given in [50_003u32, grid as u32, 0] {
                let args = committed(d, D3D12_HEAP_TYPE_UPLOAD, 16, D3D12_RESOURCE_FLAG_NONE);
                let mut p = std::ptr::null_mut();
                args.Map(0, None, Some(&mut p)).unwrap();
                for (i, w) in [given, 1u32, 1u32, 0].iter().enumerate() {
                    (p as *mut u32).add(i).write(*w);
                }
                args.Unmap(0, None);
                let dst = crate::render::sheet::buffer(d, MOST_PARTS * 12, D3D12_HEAP_TYPE_DEFAULT).unwrap();
                let out = committed(d, D3D12_HEAP_TYPE_DEFAULT, out_bytes, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
                gpu.write_buffer(&out, 0, &vec![0xef, 0xbe, 0xad, 0xde].repeat((out_bytes / 4) as usize));

                let gpu_src = args.GetGPUVirtualAddress();
                let gpu_dst = dst.clone();
                let gpu_out = out.clone();
                let root_c = root.clone();
                let pso_c = pso.clone();
                let sig_c = sig.clone();
                let sp_c = sp.clone();
                gpu.run(|l| {
                    record_split_shader(l, &sp_c, gpu_src, &gpu_dst);
                    l.SetComputeRootSignature(&root_c);
                    l.SetPipelineState(&pso_c);
                    l.ResourceBarrier(&[transition(&gpu_out, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_UNORDERED_ACCESS)]);
                    l.SetComputeRootUnorderedAccessView(1, gpu_out.GetGPUVirtualAddress());
                    for p in 0..MOST_PARTS {
                        let base = (p * GROUPS) as u32;
                        l.SetComputeRoot32BitConstants(0, 1, (&base as *const u32).cast(), 1);
                        l.ExecuteIndirect(&sig_c, 1, &gpu_dst, p * 12, None, 0);
                    }
                    let zero: u32 = 0;
                    l.SetComputeRoot32BitConstants(0, 1, (&zero as *const u32).cast(), 1);
                    l.ResourceBarrier(&[transition(&gpu_dst, D3D12_RESOURCE_STATE_INDIRECT_ARGUMENT, D3D12_RESOURCE_STATE_COMMON)]);
                    l.ResourceBarrier(&[transition(&gpu_out, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COMMON)]);
                });

                let recs = gpu.read_buffer(&dst, 0, MOST_PARTS * 12);
                for p in 0..MOST_PARTS {
                    let at = (p * 12) as usize;
                    let x = u32::from_le_bytes(recs[at..at + 4].try_into().unwrap());
                    let y = u32::from_le_bytes(recs[at + 4..at + 8].try_into().unwrap());
                    let z = u32::from_le_bytes(recs[at + 8..at + 12].try_into().unwrap());
                    let before = p as u64 * GROUPS;
                    let want = (u64::from(given).saturating_sub(before)).min(GROUPS) as u32;
                    assert_eq!((x, y, z), (want, 1, 1), "part {p} for given {given}");
                }

                let raw = gpu.read_buffer(&out, 0, out_bytes);
                let got = |slot: u64| u32::from_le_bytes(raw[(slot * 4) as usize..(slot * 4 + 4) as usize].try_into().unwrap());
                for g in 0..u64::from(given) {
                    assert_eq!(got(g * 64), g as u32, "given {given} group {g} first thread");
                    assert_eq!(got(g * 64 + 63), g as u32, "given {given} group {g} last thread");
                }
                for g in [u64::from(given), u64::from(given) + 1, grid / 2, grid - 1] {
                    if g >= u64::from(given) && g < grid {
                        assert_eq!(got(g * 64), 0xdead_beef, "group {g} beyond given {given} must not run");
                    }
                }
            }
        }
        assert!(gpu.complaints().is_empty(), "{:?}", gpu.complaints());
    }
}
