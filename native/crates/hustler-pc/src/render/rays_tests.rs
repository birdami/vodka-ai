// VODKA Continued, 2026-12-31. Check instance table selection independently of the device.
// VODKA Continued, 2026-12-26. Extend ClemEsBot1's instance guard to compacted structures.
// https://git.gtahub.st/ClemEsBot1/vodka-continued/commit/d400e8dd7a39c2ddb2f8676a94e706d290329264
// VODKA Continued, 2026-12-26. Stage short ray tracing size queries without heap allocations.
// VODKA Continued, 2026-12-26. Isolate tests sharing the renderer device and counters.
//! The memory of structures and its books, sizes, and the programs that unpack geometry against what a processor makes of the same bytes.
//! (Builds and what rays hit: `structures_tests.rs`.)
use super::*;
use crate::render::testgpu::{Gpu, committed};

#[test]
fn the_instance_table_is_needed_for_builds_or_later_capture() {
    let full = Some(32 << 20);
    assert_eq!(place_bytes(true, || panic!("builds already require the table")), full);
    assert_eq!(place_bytes(false, || true), full);
    assert_eq!(place_bytes(false, || false), None);
}

fn rays() -> Option<(Gpu, Rays)> {
    let gpu = Gpu::get()?;
    let rays = Rays::with_builds(&gpu.device, &crate::render::mapper::Mapper::new(&gpu.device).unwrap(), true).expect("structures for rays");
    Some((gpu, rays))
}

impl Rays {
    fn built(&self, address: u64, target: &Taken, built: Built, beside: u64) -> Option<u32> {
        let prepared = self.prepare(address, target, built.top, beside)?;
        let mut recording = self.recording();
        assert!(recording.current(address, &prepared));
        recording.publish(address, built);
        Some(prepared.place())
    }
}

#[test]
fn packed_sources_distinguish_reused_file_records() {
    let live = FileOwner { record: 22, source: 200 };
    assert!(!live.matches(FileOwner { record: 22, source: 100 }));
    assert!(live.matches(FileOwner { record: 11, source: 200 }), "a copied record");
    // Registration checks the record alone. A missing source is never evidence of a match.
    let registration = FileOwner { record: 22, source: 0 };
    assert!(registration.matches(live) && live.matches(registration));
    assert!(!registration.matches(FileOwner { record: 11, source: 0 }));
}

#[test]
fn memory_goes_to_who_gives_it_back() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((gpu, r)) = rays() else { return };
    let quiet = r.structures.bytes().0;
    let a = r.take(1000).unwrap();
    let b = r.take(300).unwrap();
    assert!(r.holds(a) && r.holds(b) && !r.holds(0) && !r.holds(a.wrapping_sub(1 << 40)));
    assert_eq!((a % ALIGN, b % ALIGN, r.at(a), r.at(b), r.at(a + 256)), (0, 0, Some((1000, None)), Some((300, None)), None));
    // It is dealt out again only when no list can use it any more.
    assert!(r.given_back(a, "") && !r.given_back(0x1234_5600, ""));
    assert_eq!(r.at(a), None);
    assert_ne!(r.take(1000).unwrap(), a);
    (0..=super::super::field::FRAMES).for_each(|_| r.frame());
    let file = FileOwner { record: 123, source: 456 };
    assert_eq!(r.take_for(1000, Some(file)).unwrap(), a);
    assert!(!r.piece(a, 256), "the engine cannot deal out a file allocation");
    assert!(r.given_back(a, "") && r.at_for(a, Some(file)).is_some());
    assert!(r.file_back(a, "") && r.file_back(a, "") && r.at(a).is_none());
    (0..=super::super::field::FRAMES).for_each(|_| r.frame());
    assert_eq!(r.take(1000).unwrap(), a);
    assert!(r.file_back(a, "") && r.at(a).is_some() && r.at_for(a, Some(file)).is_none());

    // A stretch the engine deals out: pieces are its own to give back, the whole is ours.
    let stretch = r.take_stretch(1 << 20).unwrap();
    assert_eq!(r.at(stretch), None);
    assert!(!r.piece(a, 256) && !r.piece(stretch + 1, 256) && !r.piece(stretch + 256, 1 << 20));
    assert!(!r.piece(stretch, u64::MAX) && !r.piece(stretch, 0));
    assert!(r.file_back(stretch, ""), "a stale file release cannot retire the stretch");
    assert!(r.piece(stretch, 4096) && r.piece(stretch + 8192, 256) && !r.piece(0x7000, 16));
    let previous = r.at_for(stretch, None).unwrap();
    assert!(r.piece(stretch, 2048));
    let old = Built { flags: 0, sum: 1, small: false, top: false };
    assert_eq!(r.built(stretch, &previous, old, 0), None, "a late build for the previous piece");
    assert_eq!(r.at(stretch), Some((2048, None)));
    assert!(r.file_back(stretch + 8192, ""));
    assert_eq!(r.at(stretch + 8192), Some((256, None)));
    assert!(!r.given_back(stretch + 8192, ""), "the engine's books have to hear of it");
    assert_eq!(r.at(stretch + 8192), None);
    assert!(r.piece(stretch + 8192, 512));
    assert!(!r.given_back(stretch, ""), "its first piece");
    assert!(r.given_back(stretch, ""), "all of it");
    assert_eq!(r.at(stretch + 8192), None);

    for at in [b, a] {
        r.given_back(at, "");
    }
    (0..=super::super::field::FRAMES).for_each(|_| r.frame());
    // (The second thousand is still taken.)
    assert_eq!(r.structures.bytes().0, quiet + 1024, "{}", r.line());
    let said = gpu.complaints();
    assert!(said.is_empty(), "{}", said.join(" | "));
}

/// The API's description of a geometry of triangles with the engine's formats in it.
pub(super) fn triangles(formats: [u32; 2], counts: [u32; 2], numbers_at: u64, corners_at: u64, stride: u64) -> Geometry {
    let both = |a: [u32; 2]| u64::from(a[0]) | u64::from(a[1]) << 32;
    Geometry([1 << 32, 0, both(formats), both(counts), numbers_at, corners_at, stride])
}

#[test]
fn only_geometry_can_be_an_instance() {
    for small in [false, true] {
        let geometry = Built { flags: ALLOW_COMPACTION, sum: 7, small, top: false };
        let instances = Built { top: true, ..geometry };
        for place in [None, Some(0), Some(4096)] {
            assert_eq!(geometry.instance_place(place), place.unwrap_or(UNKEPT));
            assert_eq!(instances.instance_place(place), NOWHERE);
        }
    }
}

#[test]
fn preparing_a_build_does_not_publish_it() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((_gpu, r)) = rays() else { return };
    let address = r.take_stretch(4096).unwrap();
    let top = Built { flags: FAST_TRACE, sum: 1, small: false, top: true };
    assert!(r.piece(address, 4096));
    let target = r.at_for(address, None).unwrap();
    let pending = r.prepare(address, &target, true, 256).unwrap();
    assert_eq!(r.shown(address), r.nothing, "before the recorder drains its batch");
    assert!(r.piece(address, 4096));
    assert!(!r.recording().current(address, &pending));
    assert_eq!(r.at(address), Some((4096, None)));

    let at = || r.at_for(address, None).unwrap();
    let before = r.generation();
    r.built(address, &at(), top, 256).unwrap();
    assert_ne!(before, r.generation());
    assert_eq!(r.shown(address), address);
    let before = r.generation();
    let pending = r.prepare(address, &at(), false, 256).unwrap();
    assert_ne!(before, r.generation());
    assert_eq!(r.shown(address), r.nothing, "the address no longer names a top level");
    assert!(r.recording().current(address, &pending));
}

#[test]
fn a_pending_update_cannot_follow_a_rebuild_or_compaction() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((_gpu, r)) = rays() else { return };
    let (a, b) = (r.take(4096).unwrap(), r.take(4096).unwrap());
    let at = |addr| r.at_for(addr, None).unwrap();
    let initial = Built { flags: ALLOW_UPDATE | ALLOW_COMPACTION, sum: 1, small: false, top: false };
    r.built(a, &at(a), initial, 256).unwrap();
    let update = r.prepare(a, &at(a), false, 256).unwrap();
    r.built(a, &at(a), Built { flags: ALLOW_COMPACTION, ..initial }, 256).unwrap();
    assert!(!r.recording().current(a, &update));
    assert!(r.prepare(a, &update, false, 256).is_none());

    let pending = r.prepare(a, &at(a), false, 256).unwrap();
    assert_eq!(r.compact(a, &at(a), b, &at(b), &mut None, || {}), Compaction::Copied);
    assert_eq!(at(b).beside, pending.beside);
    assert!(!r.recording().current(a, &pending));
}

#[test]
fn compaction_rejects_either_replaced_allocation_before_recording() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((_gpu, r)) = rays() else { return };
    let from = r.take_stretch(8192).unwrap();
    let to = from + 4096;
    let built = Built { flags: ALLOW_COMPACTION, sum: 7, small: false, top: false };
    let at = |a| r.at_for(a, None).unwrap();
    for replaced in [from, to] {
        for a in [from, to] {
            assert!(r.piece(a, 4096));
            r.built(a, &at(a), built, 256).unwrap();
        }
        let (src, dst) = r.endpoints(from, to).unwrap();
        assert!(!r.piece(replaced + ALIGN, ALIGN), "a shifted start cannot alias a live endpoint");
        assert!(!r.piece(from, 4096 + ALIGN), "a replacement cannot grow across its neighbour");
        assert!(r.piece(replaced, 4096));
        r.built(replaced, &at(replaced), built, 512).unwrap();
        let before = [from, to].map(|a| at(a).beside);
        assert_eq!(r.compact(from, &src, to, &dst, &mut None, || panic!("recorded a stale copy")), Compaction::Changed);
        assert_eq!([from, to].map(|a| at(a).beside), before);
        assert_eq!(at(to).built, Some(built));
    }
    assert_eq!(r.counts.made_small.load(Relaxed), 0);
}

#[test]
fn of_two_compactions_seen_at_once_only_the_first_is_recorded() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((_gpu, r)) = rays() else { return };
    let from = r.take_stretch(3 * 4096).unwrap();
    let to = [from + 4096, from + 2 * 4096];
    let built = Built { flags: ALLOW_COMPACTION, sum: 7, small: false, top: false };
    let at = |a| r.at_for(a, None).unwrap();
    for a in [from, to[0], to[1]] {
        assert!(r.piece(a, 4096));
        r.built(a, &at(a), built, 256).unwrap();
    }
    let seen = to.map(|to| r.endpoints(from, to).unwrap());
    let beside = at(from).beside;
    assert_eq!(r.compact(from, &seen[0].0, to[0], &seen[0].1, &mut None, || {}), Compaction::Copied);
    let before = at(to[1]);
    assert_eq!(r.compact(from, &seen[1].0, to[1], &seen[1].1, &mut None, || panic!("recorded a stale copy")), Compaction::Changed);
    assert_eq!((at(to[0]).beside, at(to[1])), (beside, before));
}

#[test]
fn compaction_keeps_both_ranges_until_the_list_retires() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((_gpu, r)) = rays() else { return };
    let built = Built { flags: ALLOW_COMPACTION, sum: 7, small: false, top: false };
    let at = |a| r.at_for(a, None).unwrap();
    let mut list = None;
    let mut copy = |from, to| {
        r.built(from, &at(from), built, 256).unwrap();
        assert_eq!(r.compact(from, &at(from), to, &at(to), &mut list, || {}), Compaction::Copied);
    };

    let (a, b) = (r.take(4096).unwrap(), r.take(4096).unwrap());
    copy(a, b);
    let c = r.take_stretch(12288).unwrap();
    let d = c + 4096;
    assert!(r.piece(c, 4096) && r.piece(d, 4096));
    copy(c, d);
    let other = r.take(4096).unwrap();
    assert!(r.given_back(a, "") && r.given_back(b, "") && r.given_back(other, ""));
    assert!(!r.given_back(c, "") && !r.given_back(d, ""));
    // Even if stalled lists stop holding back the frame counter, the field and the engine must wait.
    (0..=super::super::field::FRAMES).for_each(|_| r.frame());
    assert_eq!(r.take(4096), Some(other), "unrelated memory still retires");
    assert!(!r.piece(c + ALIGN, ALIGN) && !r.piece(d, 4096));
    assert!(r.piece(d + 4096, 4096), "an adjacent range is free");
    drop(list);
    assert!(r.piece(c, 4096) && r.piece(d, 4096));
    r.frame();
    assert_eq!([r.take(4096).unwrap(), r.take(4096).unwrap()], [a, b]);
}

#[test]
fn what_is_kept_beside_a_structure_follows_it() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((_gpu, r)) = rays() else { return };
    let is = Built { flags: ALLOW_COMPACTION, sum: 7, small: false, top: false };
    let (a, b) = (r.take(4096).unwrap(), r.take(4096).unwrap());
    // SAFETY: the mapping of the test's own.
    let place = |at: u64| unsafe { ((r.place_table().cpu + ((at - r.structures.va) / ALIGN * 4) as usize) as *const u32).read() };
    assert_eq!((place(a), r.beside(a)), (NOWHERE, None));
    let original = r.at_for(a, None).unwrap();
    let built = |at, what, bytes| r.built(at, &r.at_for(at, None).unwrap(), what, bytes).unwrap();
    let first = built(a, is, 5000);
    assert_eq!(r.shown(a), r.nothing, "geometry cannot be a trace target");
    assert!(first != 0 && first != NOWHERE);
    assert_eq!((place(a), r.beside(a)), (first, Some(first.into())));
    assert_eq!(built(a, is, 4900), first, "the same place as long as it serves");
    let more = built(a, is, 6000);
    assert_ne!(more, first);
    let compact = |from, to| r.compact(from, &r.at_for(from, None).unwrap(), to, &r.at_for(to, None).unwrap(), &mut None, || {});
    assert_eq!(compact(a, b), Compaction::Copied);
    assert_eq!((place(b), r.beside(b), r.beside(a), r.at(b)), (more, Some(more.into()), None, Some((4096, Some(Built { small: true, ..is })))));
    // Built, with nothing kept: the list says so, for those who only ask whether there is a structure. Given back, it says there is none.
    assert_eq!((built(b, is, 0), place(b)), (NOWHERE, UNKEPT));
    // Reuse the same address for instances. Retain its own lookup data,
    // but a stale reference to this address must no longer name geometry.
    let table = built(b, Built { top: true, ..is }, 4096);
    assert_eq!(r.shown(b), b);
    assert_ne!(table, NOWHERE);
    assert_eq!((place(b), r.bound(b)), (NOWHERE, Some((true, Some(table.into())))));
    assert_eq!(compact(b, a), Compaction::Copied);
    assert_eq!((place(a), r.bound(a)), (NOWHERE, Some((true, Some(table.into())))));
    assert_eq!(r.bound(b), Some((true, None)));
    assert_eq!((built(a, is, 0), place(a)), (NOWHERE, UNKEPT));
    assert_eq!(r.shown(a), r.nothing, "the address now names geometry again");
    r.given_back(a, "");
    assert_eq!(place(a), NOWHERE);
    r.given_back(b, "");
    assert_eq!(place(b), NOWHERE);
    assert_eq!(r.built(a, &original, is, 100), None, "memory given back");
    assert_eq!(r.built(0x1230_0000, &original, is, 100), None, "memory of somebody else");
}

#[test]
fn size_queries_preserve_geometry_order_and_address_presence() {
    let mut packed = triangles([PACKED, SMALL], [15, 8], 0x10, 0x20, 0x8008);
    packed.0[1] = 0x1000;
    let plain = triangles([0, FLOATS_3], [6, 3], 0, 0x40, 12);
    let boxes = Geometry([1, 2, 0x100, 24, 0, 0, 0]);
    let indexed = triangles([NUMBERS_32, FLOATS_3], [9, 6], 0x50, 0x60, 12);
    let entries = [packed.0, plain.0, boxes.0, plain.0, indexed.0];
    let addresses = entries.each_ref().map(|g| std::ptr::from_ref(g) as u64);
    for n in 0..=entries.len() {
        for (layout, at) in [(0, entries.as_ptr() as u64), (1, addresses.as_ptr() as u64)] {
            let of = Inputs { layout, ..Inputs::new(BOTTOM, FAST_TRACE, n as u32, at) };
            // SAFETY: the two arrays above live throughout the query.
            let geometries = of.geometry_indices().map(|i| unsafe { of.geometry(i) });
            with_prebuild(geometries, |all| {
                assert_eq!(all.len(), n);
                for (i, g) in all.iter().enumerate() {
                    // SAFETY: read the union member for the expected type after checking it.
                    if i == 2 {
                        assert_eq!(g.Type, D3D12_RAYTRACING_GEOMETRY_TYPE_PROCEDURAL_PRIMITIVE_AABBS);
                        let a = unsafe { g.Anonymous.AABBs };
                        assert_eq!((a.AABBCount, a.AABBs.StartAddress, a.AABBs.StrideInBytes), (2, ALIGN, 24));
                    } else {
                        assert_eq!(g.Type, D3D12_RAYTRACING_GEOMETRY_TYPE_TRIANGLES);
                        let t = unsafe { g.Anonymous.Triangles };
                        let expected = match i {
                            0 => (ALIGN, ALIGN, 15, 8),
                            4 => (0, ALIGN, 9, 6),
                            _ => (0, 0, 0, 3),
                        };
                        assert_eq!((t.Transform3x4, t.IndexBuffer, t.IndexCount, t.VertexCount), expected);
                        assert_eq!((t.VertexBuffer.StartAddress, t.VertexBuffer.StrideInBytes), (ALIGN, 12));
                    }
                }
            });
        }
    }
    assert!(Inputs::new(TOP, FAST_BUILD, 500, 0x1000).geometry_indices().is_empty());
    assert!(Inputs::new(BOTTOM, FAST_TRACE, 10, 0).geometry_indices().is_empty());
}

#[test]
fn a_structure_is_as_big_as_what_the_card_takes_for_it() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((gpu, r)) = rays() else { return };
    let size = |g: &[Geometry], flags| {
        let of = Inputs::new(BOTTOM, flags, g.len() as u32, g.as_ptr() as u64);
        // SAFETY: a description and geometries of the test's.
        unsafe { r.sizes_of(std::ptr::from_ref(&of) as usize) }
    };
    let plain = triangles([NUMBERS_16, FLOATS_3], [300, 200], 0x10, 0x20, 12);
    let own = triangles([PACKED, SMALL], [300, 200], 0x10, 0x20, 0x8008);
    assert!(own.packed() && own.small() && own.turned() && own.stride() == 8 && own.triangles() == 100);
    let [result, notes, _] = size(&[plain], FAST_TRACE);
    assert!(result > 4096 && notes > 0 && result % ALIGN == 0, "{result} {notes}");
    assert_eq!(size(&[own], FAST_TRACE), size(&[plain], FAST_TRACE), "the engine's formats are a PC's when it is built");
    assert!(size(&[plain, plain], FAST_TRACE)[0] > result);
    assert_eq!(size(&[plain], FAST_TRACE | 0x100), size(&[plain], FAST_TRACE), "flags a PC does not have");
    // Descriptions behind a list of addresses.
    let list = [&raw const plain as u64, &raw const own as u64];
    let of = Inputs { layout: 1, ..Inputs::new(BOTTOM, 0, 2, list.as_ptr() as u64) };
    // SAFETY: as above.
    assert_eq!(unsafe { of.geometries() }, [plain, own]);
    let tops = Inputs::new(TOP, FAST_BUILD, 500, 0x1000);
    assert_eq!(tops.wanted(), FAST_TRACE);
    assert!(r.sizes(&tops, &[])[0] >= 64 * 500);
    // Numbers change from frame to frame, what it is made of does not.
    let sum = |g: Geometry, flags| Inputs::new(BOTTOM, flags, 1, 0).sum(&[g]);
    let mut moved = plain;
    moved.0[5] += 512;
    assert_eq!(sum(plain, 1), sum(moved, 1));
    moved.0[3] += 3;
    assert!(sum(plain, 1) != sum(moved, 1) && sum(plain, 1) != sum(plain, 5));
    let said = gpu.complaints();
    assert!(said.is_empty(), "{}", said.join(" | "));
}

/// Numbers that look like chance and are the same every time.
fn chance(seed: &mut u64) -> u32 {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (*seed >> 33) as u32
}

/// Runs one of the programs over bytes: its constants, how many groups, how many words it writes.
fn run(gpu: &Gpu, r: &Rays, which: Program, source: &[u8], words: &[u32], groups: u32, out: usize) -> Vec<u32> {
    let from = committed(&gpu.device, D3D12_HEAP_TYPE_DEFAULT, source.len() as u64 + 16, D3D12_RESOURCE_FLAG_NONE);
    let to = own_buffer(&gpu.device, 4 * out as u64 + 256).unwrap();
    gpu.write_buffer(&from, 0, source);
    // SAFETY: buffers of the test's; a program of ours, with its parameters.
    gpu.run(|l| unsafe {
        l.SetComputeRootSignature(&r.signature);
        l.SetPipelineState(r.program(which));
        l.SetComputeRoot32BitConstants(0, words.len() as u32, words.as_ptr().cast(), 0);
        l.SetComputeRootShaderResourceView(1, from.GetGPUVirtualAddress());
        l.SetComputeRootShaderResourceView(2, from.GetGPUVirtualAddress());
        l.SetComputeRootUnorderedAccessView(3, to.GetGPUVirtualAddress());
        l.Dispatch(groups, 1, 1);
    });
    gpu.read_buffer(&to, 0, 4 * out as u64).chunks(4).map(|b| u32::from_le_bytes(b.try_into().unwrap())).collect()
}

/// A packed buffer as the processor reads it, from what the console's format is: three corners a triangle.
fn unpacked(bytes: &[u8], count: u32, most: u32, turned: bool) -> Vec<u16> {
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let (blocks, described) = ((word(0) & 0x1ffff) as usize, word(4));
    let (list, numbers) = (12 + 16 * blocks, 12 + 16 * blocks + 4 * described as usize);
    (0..count)
        .flat_map(|t| {
            if t >= described {
                return [0; 3];
            }
            let w = word(list + 4 * t as usize);
            let block = (w >> 21) as usize;
            if block >= blocks {
                return [0; 3];
            }
            let record = 12 + 16 * block;
            let first = ((word(record) >> 14 & 1) << 16 | word(record + 4) & 0xffff) as usize;
            let mut c = [0, 7, 14].map(|shift| {
                let at = numbers + 2 * (first + (w >> shift & 0x7f) as usize);
                u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap())
            });
            if turned {
                c.swap(0, 2);
            }
            if c.iter().any(|&c| u32::from(c) >= most) { [0; 3] } else { c }
        })
        .collect()
}

#[test]
fn packed_triangles_come_out_as_they_were_put_in() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((gpu, r)) = rays() else { return };
    let mut seed = 7;
    for (blocks, described, count, turned, shift) in [(3u32, 77u32, 77u32, false, 0usize), (9, 1001, 1001, true, 12), (2, 20, 31, false, 4), (300, 5000, 5000, false, 8), (0, 0, 5, true, 0)] {
        // Each block has places for 128 numbers; one of them lies past 65,536.
        let numbers = if blocks == 300 { 70_000 } else { 128 * blocks.max(1) };
        let mut bytes = vec![0u8; shift];
        let mut words = vec![blocks | 0xabc << 17, described, chance(&mut seed)];
        for b in 0..blocks {
            let first = if b == 299 { 66_000 } else { 128 * b };
            words.extend([(first >> 16) << 14 | 0x3fff, first & 0xffff | 0x7777 << 16, chance(&mut seed), chance(&mut seed)]);
        }
        for t in 0..described {
            // (One triangle names a block that is not there.)
            let block = if t == 3 { 2047 } else { chance(&mut seed) % blocks };
            words.push((0..3).fold(block << 21, |w, i| w | (chance(&mut seed) & 0x7f) << (7 * i)));
        }
        bytes.extend(words.iter().flat_map(|w| w.to_le_bytes()));
        bytes.extend((0..numbers).flat_map(|_| ((chance(&mut seed) % 2000) as u16).to_le_bytes()));
        bytes.resize(bytes.len().next_multiple_of(4), 0);
        let most = 1990;
        let want = unpacked(&bytes[shift..], count, most, turned);
        let out = 3 * count.div_ceil(2) as usize;
        let constants = [count, shift as u32, bytes.len() as u32, most, u32::from(turned)];
        let got: Vec<u16> = run(&gpu, &r, Program::Triangles, &bytes, &constants, count.div_ceil(128), out).iter().flat_map(|w| [*w as u16, (*w >> 16) as u16]).collect();
        assert!(got[..want.len()] == want, "{blocks} blocks, {described} triangles");
        // The bytes end early: nothing is read behind them, and what is missing is nothing.
        let end = (shift + 12 + 16 * blocks as usize + 4 * described as usize) as u32;
        let none = run(&gpu, &r, Program::Triangles, &bytes, &[count, shift as u32, end, most, 0], count.div_ceil(128), out);
        assert!(none.iter().all(|&w| w == 0));
    }
    let said = gpu.complaints();
    assert!(said.is_empty(), "{}", said.join(" | "));
}

#[test]
fn small_corners_come_out_where_they_were() {
    let _card_test = crate::d3d::tests::one_at_a_time();
    let Some((gpu, r)) = rays() else { return };
    let mut seed = 11;
    for (order, stride, shift) in [(0u32, 8usize, 0usize), (1, 8, 4), (2, 12, 8), (77, 20, 12)] {
        let (begin, step) = ([-100.5f32, 20.25, 3.0], [1.0f32 / 1024.0, 0.5, 0.125]);
        let count = 150;
        let mut bytes = vec![0u8; shift];
        let head = [begin[0].to_bits(), begin[1].to_bits(), begin[2].to_bits(), order, step[0].to_bits(), step[1].to_bits(), step[2].to_bits(), 9];
        bytes.extend(head.iter().flat_map(|w| w.to_le_bytes()));
        let mut want = Vec::new();
        for _ in 0..count {
            let n = [chance(&mut seed) >> 8 & 0xff_ffff, chance(&mut seed) & 0xff_ffff, chance(&mut seed) & 0xffff];
            let at = bytes.len();
            bytes.extend((n[0] << 8 | n[1] & 0xff).to_le_bytes());
            bytes.extend((n[2] << 16 | n[1] >> 8).to_le_bytes());
            bytes.resize(at + stride, 0xcc);
            let p: [f32; 3] = std::array::from_fn(|i| n[i] as f32 * step[i] + begin[i]);
            want.extend(match order {
                0 => [p[2], p[1], p[0]],
                1 => [p[1], p[2], p[0]],
                _ => p,
            });
        }
        let got = run(&gpu, &r, Program::Corners, &bytes, &[count, shift as u32, bytes.len() as u32, stride as u32, 0], count.div_ceil(64), want.len());
        for (i, (got, want)) in got.iter().map(|&w| f32::from_bits(w)).zip(&want).enumerate() {
            assert!((got - want).abs() <= want.abs() * 1e-6, "number {i} of order {order}: {got} is not {want}");
        }
    }
    // What is no number, or nowhere near a world, is none, whole.
    let head = [0f32.to_bits(), f32::NAN.to_bits(), 0, 2, 1f32.to_bits(), 1f32.to_bits(), 1f32.to_bits(), 0];
    let bytes: Vec<u8> = head.iter().chain(&[0u32, 0]).flat_map(|w| w.to_le_bytes()).collect();
    let got = run(&gpu, &r, Program::Corners, &bytes, &[1, 0, bytes.len() as u32, 8, 0], 1, 3);
    assert!(got.iter().all(|&w| f32::from_bits(w).is_nan()), "{got:x?}");
    let said = gpu.complaints();
    assert!(said.is_empty(), "{}", said.join(" | "));
}
