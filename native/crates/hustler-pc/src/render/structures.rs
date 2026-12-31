// VODKA Continued, 2026-12-26. Extend ClemEsBot1's instance guard to compacted structures.
// https://git.gtahub.st/ClemEsBot1/vodka-continued/commit/d400e8dd7a39c2ddb2f8676a94e706d290329264
// VODKA Continued, 2026-12-26. Adapted from hungryshark (HungrySharkNet), Darner #1192, GPL-3.0-or-later.
// https://git.gtahub.st/TrustNo1/Darner/pulls/1192 at 483874ab00e6784d7c228a741975ae241c60a3ad
// VODKA Continued, 2026-12-30. Retain ray build scratch through the lists that use it.
//! The recorder's part of [`super::super::rays`]: structures are built, brought up to date, made smaller, and bound.
use super::super::rays::{self, ALLOW_COMPACTION, ALLOW_UPDATE, Built, Compaction, Geometry, Inputs, NOWHERE, PACKED_HEAD, Program as Step, SMALL_HEAD, TOP};
use super::super::records;
use super::*;

/// Room for builds to work in, at first. A build that needs more gets it.
const BENCH: u64 = 32 << 20;
/// Threads of a group of our programs, and what one thread of the unpacking of triangles does.
const THREADS: u32 = 64;
const TRIANGLES_A_THREAD: u32 = 2;

/// Memory of the card's for what lies between the engine's data and a structure: unpacked triangles and corners, the builder's own notes, and
/// the sizes structures can be made smaller to. What one build wrote there is of no use to the next.
pub(super) struct Bench<T = ID3D12Resource> {
    buffer: T,
    va: u64,
    bytes: u64,
    used: u64,
    // Only buffers used by this list. A later batch can outgrow the first one.
    recorded: bool,
    earlier: Vec<T>,
}

impl<T: Clone> Bench<T> {
    fn new(buffer: T, va: u64, bytes: u64, before: Option<Self>) -> Self {
        let mut earlier = Vec::new();
        if let Some(old) = before {
            earlier = old.earlier;
            if old.recorded {
                earlier.push(old.buffer);
            }
        }
        Self { buffer, va, bytes, used: 0, recorded: false, earlier }
    }

    fn take_recorded(&mut self) -> Option<(T, Vec<T>)> {
        let last = if std::mem::take(&mut self.recorded) { self.buffer.clone() } else { self.earlier.pop()? };
        Some((last, std::mem::take(&mut self.earlier)))
    }
}

impl Bench {
    pub(super) fn retain(&mut self, open: &mut Open) {
        let Some((last, mut earlier)) = self.take_recorded() else { return };
        if !earlier.is_empty() {
            earlier.push(last);
            if open.assets.is_none() {
                open.assets = Some(Assets::Benches(earlier));
            } else {
                open.retain(earlier);
            }
        } else if open.assets.is_none() {
            // The common single buffer needs no allocation on the list.
            open.assets = Some(Assets::Bench(last));
        } else if let Some(Assets::Raw(_, scratch @ None)) = &mut open.assets {
            *scratch = Some(last);
        } else {
            open.retain(last);
        }
    }
}

/// A structure the engine wants built.
struct Job {
    of: Inputs,
    to: u64,
    /// It is there already and its corners moved.
    again: bool,
    /// The engine's buffer that takes the size it can be made smaller to (0: none).
    size_to: usize,
    /// Geometry record of a file being unpacked, used only as an identity.
    file: Option<rays::FileOwner>,
}

/// One of our programs, with what it reads and writes.
struct Run {
    build: u64,
    step: Step,
    words: Vec<u32>,
    from: [u64; 2],
    to: u64,
    /// The second thing it writes, if it does.
    beside: u64,
    groups: u32,
}

/// Builds that can run beside each other, and what has to run before them.
#[derive(Default)]
struct Batch {
    unpacking: Vec<Run>,
    /// What reads the same as the builds.
    beside: Vec<Run>,
    builds: Vec<Build>,
}

struct Build {
    to: u64,
    target: rays::Taken,
    built: Built,
    of: Inputs,
    again: bool,
    /// Instances, where they are on the card.
    instances: u64,
    geometries: Vec<D3D12_RAYTRACING_GEOMETRY_DESC>,
    notes: u64,
    /// Where on the bench its smaller size goes, and the engine's buffer for that.
    size: Option<(u64, usize)>,
}

impl Batch {
    /// A discarded build must not write a table that compaction has moved to another structure.
    fn retain(&mut self, mut current: impl FnMut(&Build) -> bool) {
        for stale in self.builds.extract_if(.., |b| !current(b)) {
            self.unpacking.retain(|r| r.build != stale.to);
            self.beside.retain(|r| r.build != stale.to);
        }
    }

    /// Instances can reference any bottom-level structure. Finish the
    /// preceding level before reading it or rebuilding what it reads.
    fn conflicts(&self, to: u64, top: bool) -> bool {
        self.builds.first().is_some_and(|b| (b.of.kind == TOP) != top) || self.builds.iter().any(|b| b.to == to)
    }
}

#[cfg(test)]
fn test_build(to: u64, top: bool) -> Build {
    Build {
        to,
        target: rays::Taken::default(),
        built: Built { top, flags: 0, sum: 0, small: false },
        of: Inputs::new(if top { TOP } else { 1 }, 0, 1, 0),
        again: false,
        instances: 0,
        geometries: Vec::new(),
        notes: 0,
        size: None,
    }
}

#[test]
fn build_lists_hold_each_scratch_buffer_until_release() {
    let buffers = [Arc::new(32), Arc::new(64), Arc::new(128)];
    let owners = || buffers.each_ref().map(Arc::strong_count);
    let mut bench = Bench::new(buffers[0].clone(), 0, 32, None);
    assert!(bench.take_recorded().is_none());
    bench.recorded = true;
    let first = bench.take_recorded().unwrap();
    assert!(first.1.is_empty());
    assert!(bench.take_recorded().is_none());
    bench.recorded = true;
    for buffer in &buffers[1..] {
        bench = Bench::new(buffer.clone(), 0, **buffer, Some(bench));
        bench.recorded = true;
    }
    let second = bench.take_recorded().unwrap();
    assert_eq!(second.1.len(), 2);
    assert!(bench.take_recorded().is_none());
    assert_eq!(owners(), [3, 2, 3]);
    drop(second);
    assert_eq!(owners(), [2, 1, 2]);
    drop(first);
    assert_eq!(owners(), [1, 1, 2]);
    bench = Bench::new(Arc::new(256), 0, 256, Some(bench));
    assert!(bench.take_recorded().is_none());
    assert_eq!(owners(), [1, 1, 1]);
}

#[test]
fn dependent_levels_need_separate_batches() {
    for top in [false, true] {
        let mut batch = Batch::default();
        assert!(!batch.conflicts(256, top));
        batch.builds.push(test_build(256, top));
        assert!(batch.conflicts(256, top));
        assert!(!batch.conflicts(512, top));
        assert!(batch.conflicts(512, !top));
    }
}

#[test]
fn a_replaced_build_drops_only_its_own_dispatches() {
    let mut batch = Batch::default();
    for build in [256, 512] {
        let run = |step| Run { build, step, words: vec![], from: [0; 2], to: 0, beside: 0, groups: 1 };
        batch.builds.push(test_build(build, false));
        batch.unpacking.extend([run(Step::Triangles), run(Step::Corners)]);
        batch.beside.push(run(Step::Positions));
    }
    batch.retain(|b| b.to == 512);
    assert_eq!((batch.builds.len(), batch.builds[0].to), (1, 512));
    assert_eq!((batch.unpacking.len(), batch.beside.len()), (2, 1));
    assert!(batch.unpacking.iter().chain(&batch.beside).all(|r| r.build == 512));
}

/// An address on the card as our programs take one: on 16 bytes, and what is left of it.
fn split(va: u64) -> (u64, u32) {
    (va & !15, (va & 15) as u32)
}

impl Recorder {
    /// The engine builds structures: for each its record (its sizes, the buffer for its smaller size, what it is made of), where it goes, and
    /// whether it is there already (empty: none of them).
    ///
    /// # Safety
    /// As [`Recorder::begin`]; records of the engine's.
    pub(crate) unsafe fn build(&mut self, records: &[usize], to: &[u64], again: &[u8]) {
        let job = |(i, (&record, &to)): (usize, (&usize, &u64))| {
            let again = again.get(i).is_some_and(|&a| a != 0);
            // SAFETY: the caller's.
            let (of, size_to) = unsafe { (get::<Inputs>(record + 0x28), get::<usize>(record + 0x20)) };
            let small = !again && of.kind != TOP && of.flags & ALLOW_COMPACTION != 0;
            Job { of, to, again, size_to: if small { size_to } else { 0 }, file: None }
        };
        let jobs: Vec<Job> = records.iter().zip(to).enumerate().map(job).collect();
        // SAFETY: the caller's.
        unsafe { self.structures(&jobs) };
    }

    /// The engine unpacks structures of the game's files: they are built out of the geometry that came with them.
    ///
    /// # Safety
    /// As [`Self::build`].
    pub(crate) unsafe fn unpack(&mut self, from: &[u64], to: &[u64], records: &[usize]) {
        let jobs: Vec<_> = records.iter().zip(to).enumerate().filter_map(|(i, (&record, &to))| {
            if record == 0 || to == 0 {
                return None;
            }
            let file = rays::FileOwner { record, source: from.get(i).copied().unwrap_or(0) };
            // SAFETY: the caller's.
            Some(Job { of: unsafe { get(record + 0x28) }, to, again: false, size_to: 0, file: Some(file) })
        }).collect();
        // SAFETY: the caller's.
        unsafe { self.structures(&jobs) };
    }

    /// The engine makes structures smaller: from where, to where.
    ///
    /// # Safety
    /// As [`Recorder::begin`].
    pub(crate) unsafe fn make_small(&mut self, from: &[u64], to: &[u64]) {
        // SAFETY: the caller's, all the way down.
        unsafe {
            if from.is_empty() || !self.shared().rays.on() || !self.begin() {
                return;
            }
            self.barriers();
            let r = self.shared();
            let list = self.list();
            self.mark(clock::STRUCTURES, || "structures for rays".into());
            self.tracker.memory();
            self.tracker.emit(&list);
            for (&from, &to) in from.iter().zip(to) {
                let Some((source @ rays::Taken { built: Some(built), .. }, target)) = r.rays.endpoints(from, to) else {
                    r.why("a structure to be made smaller that was never built, or has no memory of ours");
                    continue;
                };
                debug_assert!(target.len != 0);
                let pins = &mut self.open.as_mut().expect("a list is open").compactions;
                match r.rays.compact(from, &source, to, &target, pins, || {
                    list.CopyRaytracingAccelerationStructure(to, from, D3D12_RAYTRACING_ACCELERATION_STRUCTURE_COPY_MODE_COMPACT);
                }) {
                    Compaction::Copied => {}
                    Compaction::Changed => r.why("a ray compaction with changed or identical allocations"),
                    Compaction::NotAllowed => {
                        r.why("a structure to be made smaller that was not built for it");
                        if !built.top {
                            // The reservation prevents a replacement from being picked up by the normal build path.
                            self.structures(&[Job { of: Inputs::of_nothing(), to, again: false, size_to: 0, file: None }]);
                            if let (Some(bench), Some(pin)) = (&self.bench, self.open.as_ref().and_then(|open| open.compactions.as_ref())) {
                                pin.keep(&bench.buffer);
                            }
                        }
                    }
                }
            }
            rays::barrier(&list);
            self.tracker.memory();
            self.worked = true;
        }
    }

    /// The structure an entry of a table names, together with its `beside` pool offset. One that was never built is one with nothing in it,
    /// or `None` where the card may hang in that ([`Rays::waits_for_built`](super::super::rays::Rays)).
    ///
    /// # Safety
    /// As [`Recorder::begin`].
    pub(super) unsafe fn structure_and_beside(&mut self, n: usize, i: usize, entry: u32) -> Option<(u64, Option<u64>)> {
        let r = self.shared();
        // SAFETY: the caller's.
        match unsafe { self.structure_named(n, i, entry) } {
            Some(at) => match self.ray_bound(at) {
                Some((true, beside)) => Some((at, beside)),
                _ => {
                    if r.rays.on() {
                        r.why_of("a structure for rays that was not built", || format!("{at:#x}"));
                        if r.rays.waits_for_built && r.rays.holds(at) {
                            return None;
                        }
                    }
                    Some((r.rays.nothing, None))
                }
            },
            None => Some((r.rays.nothing, None)),
        }
    }

    /// The address in the record there, whether something is built at it or not.
    ///
    /// # Safety
    /// As [`Recorder::begin`].
    pub(super) unsafe fn structure_named(&mut self, n: usize, i: usize, entry: u32) -> Option<u64> {
        // SAFETY: the caller's; a record of ours has eight words.
        let at = unsafe {
            let record = self.cell(n, i, entry).record;
            if record == 0 { None } else { records::structure_of(&get::<records::Words>(record as usize)) }
        };
        at.filter(|&at| at != 0)
    }

    unsafe fn structures(&mut self, jobs: &[Job]) {
        // SAFETY: the caller's, all the way down.
        unsafe {
            if jobs.is_empty() || !self.shared().rays.on() || !self.begin() {
                return;
            }
            self.barriers();
            let r = self.shared();
            let mut batch = Batch::default();
            for job in jobs {
                // An update in this batch can depend on the previous build at the same address.
                if batch.conflicts(job.to, job.of.kind == TOP) {
                    self.finish(&mut batch);
                }
                let Some(target) = r.rays.at_for(job.to, job.file) else {
                    r.rays.missing(job.to, job.file, job.of.kind == TOP, job.again);
                    r.why("a structure without memory of ours");
                    continue;
                };
                if let Err(why) = self.prepare(&mut batch, job, &target) {
                    r.why(&why);
                    // Only geometry can stand in for an instance. Trace targets already have a safe empty top level.
                    if job.of.kind != TOP && target.built.is_none() && target.len >= r.rays.least && job.of.count != 0 {
                        let empty = Job { of: Inputs::of_nothing(), to: job.to, again: false, size_to: 0, file: job.file };
                        let _ = self.prepare(&mut batch, &empty, &target);
                    }
                }
            }
            self.finish(&mut batch);
            if jobs.iter().any(|j| j.of.kind == TOP) {
                r.views.show_structures();
            }
            if listing::rays() {
                for job in jobs.iter().filter(|j| j.of.kind == TOP) {
                    let mut instances = vec![0u8; 64 * job.of.count as usize];
                    if r.space.read(r.space.title_address(job.of.at), instances.as_mut_ptr(), instances.len() as u64) {
                        listing::lay(format!("-top-{:x}.bin", job.to), instances);
                    }
                }
            }
            if listing::on() {
                let pipe = if self.compute_queue { Pipe::Async } else { Pipe::Compute };
                let what: Vec<String> = jobs.iter().map(|j| format!("{:#x}{} of {}", j.to, if j.again { " again" } else { "" }, j.of.count)).collect();
                self.write_down(pipe, &format!("structures {}", what.join(", ")), None, None, None);
            }
        }
    }

    /// Keeps all that rays can hit for files beside the frame's list, if it is wanted ([`listing::rays`]).
    ///
    /// # Safety
    /// As [`Recorder::begin`].
    pub(crate) unsafe fn keep_rays(&mut self) {
        // SAFETY: the caller's; buffers that live as long as the renderer.
        unsafe {
            if !listing::rays() || !self.begin() {
                return;
            }
            self.barriers();
            let (list, r) = (self.list(), self.shared());
            self.tracker.memory();
            self.tracker.emit(&list);
            for (end, buffer, bytes) in r.rays.all() {
                listing::keep(&list, &r.device, end.into(), buffer, 0, bytes);
            }
            listing::lay("-structures.txt".into(), r.rays.text().into_bytes());
            listing::lay("-past.txt".into(), r.rays.past().into_bytes());
            self.tracker.memory();
            self.worked = true;
        }
    }

    /// The card's address of bytes of the engine's (0: they are nowhere).
    fn on_card(&self, address: u64, len: u64) -> u64 {
        let space = &self.shared().space;
        let address = space.title_address(address);
        self.reach("a ray structure's input", address, len);
        space.va(address)
    }

    /// Room on the bench, which was seen to have it.
    fn bench(&mut self, bytes: u64) -> u64 {
        let b = self.bench.as_mut().expect("a bench");
        let at = b.used;
        b.used = (at + bytes).next_multiple_of(256);
        debug_assert!(b.used <= b.bytes);
        b.va + at
    }

    /// Adds a job to those that can run beside each other. What is in the way of it runs first.
    unsafe fn prepare(&mut self, batch: &mut Batch, job: &Job, target: &rays::Taken) -> Result<(), String> {
        let r = self.shared();
        let all = &r.rays;
        let top = job.of.kind == TOP;
        let (room, before) = (target.len, target.built);
        // SAFETY: the caller's: geometry the engine has described.
        let geometries = unsafe { job.of.geometries() };
        let sum = job.of.sum(&geometries);
        let again = job.again && before.is_some_and(|b| b.sum == sum && b.flags & ALLOW_UPDATE != 0);
        // (Asked now: what the engine was told once may have been for fewer instances.)
        let sizes = all.sizes(&job.of, &geometries);
        if !again && sizes[0] > room {
            return Err("a structure that takes more than its memory".into());
        }
        let notes = sizes[if again { 2 } else { 1 }].max(256).next_multiple_of(256);

        // Where everything is, before anything is written down of it.
        let instances = if top { self.on_card(job.of.at, 64 * u64::from(job.of.count)) } else { 0 };
        if top && job.of.count != 0 && instances == 0 {
            return Err("a structure whose instances are nowhere".into());
        }
        let mut places = Vec::with_capacity(geometries.len());
        for g in &geometries {
            let [numbers, corners] = g.bytes();
            let numbers_at = if g.counts().0 != 0 { self.on_card(g.numbers_at(), numbers) } else { 0 };
            // (What says how to read small corners lies in front of them.)
            let head = if g.small() { SMALL_HEAD } else { 0 };
            let corners_at = match if corners != 0 { self.on_card(g.corners_at() - head, head + corners) } else { 0 } {
                0 => 0,
                at => at + head,
            };
            if numbers != 0 && g.counts().0 != 0 && numbers_at == 0 || corners != 0 && corners_at == 0 {
                return Err("a structure whose triangles are nowhere".into());
            }
            places.push([numbers_at, corners_at]);
        }

        if top && crash::on() {
            // SAFETY: the caller's.
            unsafe { self.look_at(job) };
        }
        let descriptions = if top { 64 * u64::from(job.of.count) } else { 0 };
        let needs = notes + 512 + descriptions + geometries.iter().map(|g| g.unpacked().iter().sum::<u64>()).sum::<u64>();
        // SAFETY: the caller's.
        unsafe { self.make_room(batch, needs) }?;
        let triangles: u32 = geometries.iter().map(Geometry::triangles).sum();
        let kept = if top { 4 * u64::from(job.of.count) } else { 4 * (geometries.len() as u64 + 2) + 36 * u64::from(triangles) };
        let is = Built { flags: job.of.wanted(), sum, top, small: again && before.is_some_and(|b| b.small) };
        let Some(target) = all.prepare(job.to, target, top, kept) else {
            // This job is obsolete. An error would ask the caller to retry the same allocation with empty geometry.
            r.why("a ray destination changed during its build");
            return Ok(());
        };
        let place = target.place();
        let mut build = Build { to: job.to, target, built: is, of: job.of, again, instances, geometries: Vec::with_capacity(geometries.len()), notes: 0, size: None };

        let mut first = 0;
        for (i, (g, &[mut numbers_at, mut corners_at])) in geometries.iter().zip(&places).enumerate() {
            let [numbers, corners] = g.unpacked();
            if numbers != 0 {
                let to = self.bench(numbers);
                let (from, at) = split(numbers_at);
                let end = self.end_of(g.numbers_at(), at);
                let words = vec![g.triangles(), at, end, g.counts().1, u32::from(g.turned())];
                batch.unpacking.push(Run { build: job.to, step: Step::Triangles, words, from: [from; 2], to, beside: 0, groups: g.triangles().div_ceil(THREADS * TRIANGLES_A_THREAD) });
                numbers_at = to;
            } else if g.turned() {
                r.why("a geometry whose triangles are turned and not packed");
            }
            if corners != 0 {
                let to = self.bench(corners);
                let (from, at) = split(corners_at - SMALL_HEAD);
                let end = self.end_of(g.corners_at() - SMALL_HEAD, at);
                let words = vec![g.counts().1, at, end, g.stride() as u32, 0];
                batch.unpacking.push(Run { build: job.to, step: Step::Corners, words, from: [from; 2], to, beside: 0, groups: g.counts().1.div_ceil(THREADS) });
                corners_at = to;
            }
            // (Rows of four floats, in the record itself.)
            let rows = match g.transform() {
                0 => [1.0f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0],
                // SAFETY: the caller's.
                at => unsafe { get(at as usize) },
            };
            let moved = if g.transform() == 0 {
                0
            } else {
                let (at, to) = self.room(48, 16);
                // SAFETY: room for them.
                unsafe { to.cast::<[f32; 12]>().write_unaligned(rows) };
                r.views.tables.va + at
            };
            build.geometries.push(g.for_card([moved, numbers_at, corners_at]));
            if place != NOWHERE {
                let ((from, at), (others, numbers_from)) = (split(corners_at), split(numbers_at));
                let here = if g.counts().1 == 0 { 0 } else { g.triangles() };
                let mut words: Vec<u32> = rows.iter().map(|f| f.to_bits()).collect();
                words.extend([here, first, i as u32, geometries.len() as u32]);
                words.extend([g.corners_format(), if g.small() { 12 } else { g.stride() as u32 }, at, g.counts().1]);
                words.extend([g.number_bytes(), numbers_from, place, triangles]);
                let of_nothing = r.nothing.va;
                let from = [if from == 0 { of_nothing } else { from }, if others == 0 { of_nothing } else { others }];
                batch.beside.push(Run { build: job.to, step: Step::Positions, words, from, to: all.pool(), beside: 0, groups: here.div_ceil(THREADS).max(1) });
            }
            first += g.triangles();
        }
        if top && job.of.count != 0 {
            let (table, [low, high, entries]) = all.places();
            let (from, at) = split(instances);
            let words = vec![job.of.count, at, place, low, high, entries];
            let beside = self.bench(descriptions);
            build.instances = beside;
            batch.unpacking.push(Run { build: job.to, step: Step::Instances, words, from: [from, table], to: all.pool(), beside, groups: job.of.count.div_ceil(THREADS) });
        }
        build.notes = self.bench(notes);
        if job.size_to != 0 {
            build.size = Some((self.bench(8), job.size_to));
        }
        batch.builds.push(build);

        let c = &all.counts;
        if top {
            c.of_instances.fetch_add(1, Relaxed);
            c.instances.fetch_add(job.of.count.into(), Relaxed);
        } else {
            if again { &c.updated } else { &c.built }.fetch_add(1, Relaxed);
            c.anew.fetch_add(u64::from(job.again && !again), Relaxed);
            c.of_files.fetch_add(u64::from(job.file.is_some() && job.of.count != 0), Relaxed);
            c.triangles.fetch_add(triangles.into(), Relaxed);
        }
        Ok(())
    }

    /// What the instances of a structure name that the builder must not see ([`crash`]): read from the card's memory, slowly.
    unsafe fn look_at(&self, job: &Job) {
        let r = self.shared();
        for i in 0..job.of.count {
            let mut d = [0u32; 16];
            // SAFETY: our own words; memory that was seen to be there.
            if !unsafe { r.space.read(r.space.title_address(job.of.at + 64 * u64::from(i)), d.as_mut_ptr().cast(), 64) } {
                r.why("instances that cannot be read");
                return;
            }
            let at = u64::from(d[14]) | u64::from(d[15]) << 32;
            let bad = match r.rays.at(at) {
                _ if at == job.to => Some("an instance of the structure being built"),
                Some((_, Some(built))) if built.top => Some("an instance of another top-level structure"),
                Some((_, Some(built))) if built.flags & !0x3f == 0 => None,
                Some((_, Some(_))) => Some("an instance of a structure with odd flags"),
                Some((_, None)) => Some("an instance of a structure nobody built"),
                None if at == 0 => Some("an instance of no structure"),
                None if r.rays.holds(at) => Some("an instance of a structure that was given back or never taken"),
                None => Some("an instance of a structure that is not ours"),
            };
            if let Some(why) = bad {
                r.why_of(why, || format!("{i} of {} for {:#x}: {d:x?}", job.of.count, job.to));
            }
            if d[..12].iter().any(|f| f & 0x7f80_0000 == 0x7f80_0000) {
                r.why_of("an instance that lies nowhere", || format!("{i} of {} for {:#x}: {d:x?}", job.of.count, job.to));
            }
        }
    }

    /// How far a program of ours may read from an address of the engine's on, counted from the 16 bytes it lies in (`at` behind them).
    fn end_of(&self, address: u64, at: u32) -> u32 {
        let space = &self.shared().space;
        (space.room(space.title_address(address)) + u64::from(at)).min(0xffff_fff0) as u32 & !3
    }

    /// Sees to it that the bench has room for a build.
    unsafe fn make_room(&mut self, batch: &mut Batch, bytes: u64) -> Result<(), String> {
        if self.bench.as_ref().is_none_or(|b| b.used + bytes > b.bytes) {
            // SAFETY: the caller's.
            unsafe { self.finish(batch) };
        }
        if self.bench.as_ref().is_none_or(|b| bytes > b.bytes) {
            let r = self.shared();
            let bytes = bytes.next_power_of_two().max(BENCH);
            let buffer = rays::own_buffer(&r.device, bytes)?;
            // SAFETY: a plain query.
            let va = unsafe { buffer.GetGPUVirtualAddress() };
            self.bench = Some(Bench::new(buffer, va, bytes, self.bench.take()));
        }
        Ok(())
    }

    /// Records everything of a batch.
    unsafe fn finish(&mut self, batch: &mut Batch) {
        let mut batch = std::mem::take(batch);
        if let Some(b) = &mut self.bench {
            b.recorded |= !batch.builds.is_empty();
            b.used = 0;
        }
        if batch.builds.is_empty() {
            return;
        }
        debug_assert!(batch.builds.iter().all(|b| b.of.kind == batch.builds[0].of.kind), "mixed build levels without a barrier");
        let r = self.shared();
        let list = self.list();
        self.mark(clock::STRUCTURES, || "structures for rays".into());
        self.tracker.memory();
        self.tracker.emit(&list);
        // SAFETY: the caller's list; buffers that live as long as it runs; programs of ours, whose root signature has these parameters.
        unsafe {
            let run = |runs: &[Run]| {
                let mut last = None;
                for step in runs {
                    if last != Some(step.step) {
                        last = Some(step.step);
                        list.SetPipelineState(r.rays.program(step.step));
                    }
                    list.SetComputeRoot32BitConstants(0, step.words.len() as u32, step.words.as_ptr().cast(), 0);
                    list.SetComputeRootShaderResourceView(1, step.from[0]);
                    list.SetComputeRootShaderResourceView(2, step.from[1]);
                    list.SetComputeRootUnorderedAccessView(3, step.to);
                    list.SetComputeRootUnorderedAccessView(4, if step.beside != 0 { step.beside } else { step.to });
                    list.Dispatch(step.groups, 1, 1);
                }
            };
            let mut recording = r.rays.recording();
            let prepared = batch.builds.len();
            batch.retain(|b| recording.current(b.to, &b.target));
            if !batch.unpacking.is_empty() || !batch.beside.is_empty() {
                list.SetComputeRootSignature(&r.rays.signature);
                self.state = 0;
                self.sets[1].anew(0);
            }
            if !batch.unpacking.is_empty() {
                run(&batch.unpacking);
                rays::barrier(&list);
                r.rays.counts.unpacked.fetch_add(batch.unpacking.iter().filter(|r| r.step != Step::Instances).count() as u64, Relaxed);
            }
            run(&batch.beside);
            for b in &batch.builds {
                self.crumb(|| format!("build {:#x} kind {} of {} flags {:#x}{}", b.to, b.of.kind, b.of.count, b.of.wanted(), if b.again { " again" } else { "" }));
                let flags = if b.again { r.rays.again(b.of.wanted()) } else { b.of.wanted() };
                let count = if b.of.kind == TOP { b.of.count } else { b.geometries.len() as u32 };
                let desc = D3D12_BUILD_RAYTRACING_ACCELERATION_STRUCTURE_DESC {
                    DestAccelerationStructureData: b.to,
                    Inputs: rays::inputs(b.of.kind, flags, count, b.instances, &b.geometries),
                    SourceAccelerationStructureData: if b.again { b.to } else { 0 },
                    ScratchAccelerationStructureData: b.notes,
                };
                let size = b.size.map(|(at, _)| D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_DESC {
                    DestBuffer: at,
                    InfoType: D3D12_RAYTRACING_ACCELERATION_STRUCTURE_POSTBUILD_INFO_COMPACTED_SIZE,
                });
                list.BuildRaytracingAccelerationStructure(&desc, size.as_ref().map(std::slice::from_ref));
                recording.publish(b.to, b.built);
            }
            drop(recording);
            if batch.builds.len() != prepared {
                r.why("a ray destination changed during its build");
            }
            rays::barrier(&list);
            // The engine's processor reads the sizes some frames from now. Until then they say nothing.
            let mut copied = false;
            for (at, object) in batch.builds.iter().filter_map(|b| b.size) {
                let address = r.space.title_address(self.arguments_in(object, 0));
                self.reach("a ray structure's size", address, 8);
                if let Some(p) = r.space.pointer(address) {
                    p.cast::<u64>().write_unaligned(0);
                }
                let (Some((buffer, to)), Some(bench)) = (r.space.place(address), &self.bench) else {
                    r.why("a structure's smaller size has nowhere to go");
                    continue;
                };
                list.CopyBufferRegion(buffer, to, &bench.buffer, at - bench.va, 8);
                copied = true;
            }
            if copied {
                rays::barrier(&list);
            }
        }
        self.tracker.memory();
        self.worked = true;
    }
}

/// (The least a packed buffer is, for a source that says nothing.)
const _: () = assert!(PACKED_HEAD == 12 && NOWHERE == u32::MAX);
