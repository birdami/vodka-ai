// VODKA Continued, 2026-12-31. Check for detached buffer heaps on a quiet pipeline turn.
// VODKA Continued, 2026-12-28. Scope skuzadev's cache notice (2c71b272) to the startup probe.
// VODKA Continued, 2026-12-28. Start adaptive cache checks after the optional probe has returned.
// VODKA Continued, 2026-12-28. Start explicit NVIDIA cache checks independently of pipeline work.
// VODKA Continued, 2026-12-28. Record observed NVIDIA mappings after startup work for the System page.
// VODKA Continued, 2026-12-28. Honor the NVIDIA startup cache controls without skipping pipeline work.
// VODKA Continued, 2026-12-28. Wire Beer raw reflection startup and fallback (skuzadev, ba99c9c4).
// VODKA Continued, 2026-12-26. Reuse programs on native pipeline objects.
// VODKA Continued, 2026-12-26. Adapted AMD preparation from cryptical1864, Hustler #7 (GPL-3.0-or-later).
// https://git.gtahub.st/skodar/CoinTosser/pulls/7 at 9db0484506c152a78df407e1802ec41949fca086
// VODKA Continued, 2026-12-31. Check mirrored uploads when the frame count stands still.
// VODKA Continued, 2026-12-31. Release startup history before processing learned pipeline batches.
//! Puts the renderer together and in the engine's place (`docs/PC_RENDER.md`, "Switches").
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::*;

use super::ahead::{Drawn, Wanted};
use super::card;
use super::collect;
use super::compiled::{self, Compiled};
use super::created;
use super::device::{self, Device, Parts};
use super::driver;
use super::engine::Engine;
use super::files::Files;
use super::frames;
use super::handles;
use super::hooks;
use super::met::Met;
use super::objects::Objects;
use super::pace::Pace;
use super::pack::Pack;
use super::pipelines::{Pipelines, kept_here};
use super::prepare;
use super::programs::Programs;
use super::recorder::Renderer;
use super::sampler_places;
use super::screen::{Asked, Screen};
use super::soon;
use super::space::Space;
use super::submit::Submission;
use super::textures::Textures;
use super::views::{Views, Writer};
use crate::system::window;

#[derive(Clone, Debug)]
pub(crate) struct CacheDisabled {
    #[allow(dead_code)]
    pub(crate) reason: String,
    pub(crate) suspects: Vec<String>,
    #[allow(dead_code)]
    pub(crate) folder: PathBuf,
}

static CACHE_DISABLED: OnceLock<CacheDisabled> = OnceLock::new();

pub(crate) fn cache_disabled() -> Option<&'static CacheDisabled> {
    CACHE_DISABLED.get()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CacheProbe {
    Idle,
    Pending,
    Checking(Instant),
}

static PROBE: Mutex<CacheProbe> = Mutex::new(CacheProbe::Idle);

impl CacheProbe {
    pub(crate) fn current() -> Self {
        *PROBE.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

// The startup-only panel may start before pc-ahead runs. Keep its timer
// alive, but count only time spent on the actual NVIDIA driver call.
struct Probe<'a>(&'a Mutex<CacheProbe>);

impl<'a> Probe<'a> {
    fn pending(state: &'a Mutex<CacheProbe>) -> Self {
        *state.lock().unwrap_or_else(PoisonError::into_inner) = CacheProbe::Pending;
        Self(state)
    }

    fn checking(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = CacheProbe::Checking(Instant::now());
    }
}

impl Drop for Probe<'_> {
    fn drop(&mut self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = CacheProbe::Idle;
    }
}

/// The buffer of the tables' words: one for every persistent view, twice, and what draws of [`super::space`]'s frames in flight need besides.
const TABLES: u64 = 64 << 20;
/// Threads that make pipelines.
const PIPELINE_THREADS: usize = 8;
/// Threads that lay out textures which came whole with their resource.
const LOAD_THREADS: usize = 2;
/// How long a draw waits for its pipeline before it is left out.
const WAIT: Duration = Duration::from_secs(5);
/// How long at the most, whatever is asked for: a pipeline that takes longer hangs.
const WAIT_MOST: Duration = Duration::from_secs(60);
/// A turn of the pipelines ([`Pipelines::turn`]).
const TURN: Duration = Duration::from_secs(1);

/// Where this renderer finds its things.
pub struct Places {
    /// The pack with the PC programs ([`super::pack`]). Beside it, with the ending `pipelines`, lies the list of the engine's pipelines.
    pub programs: PathBuf,
    /// The folder for what is kept of pipelines from run to run.
    pub pipelines: PathBuf,
}

/// The folder for what is kept of pipelines (`LARP_PC_RENDER_KEEP=0`: nothing is).
pub(super) fn folder(places: &Places) -> Option<PathBuf> {
    let kept = !std::env::var("LARP_PC_RENDER_KEEP").is_ok_and(|v| v.trim() == "0");
    kept.then(|| places.pipelines.join("pc"))
}

/// The lists of the engine's pipelines: what it was seen to create anywhere, a file beside the pack; what else it created on this PC ([`met`]), also
/// with the renderer before this one. (A few are created only where the game needs them, so no single run knows them all.)
pub(super) fn known(places: &Places) -> Vec<PathBuf> {
    vec![places.programs.with_extension("pipelines"), prepare::own_list(places), places.pipelines.join("created-pipelines.bin")]
}

static RESET_ONCE: OnceLock<Result<bool, String>> = OnceLock::new();

/// Runs `LARP_PC_RENDER_RESET_CACHE=1` at most once per process launch before any
/// offline prepare or cache open. Returning `Err` tells `kept()` not to open stale blobs.
pub(super) fn reset_cache_once(folder: &Path) -> Result<bool, String> {
    RESET_ONCE
        .get_or_init(|| {
            if !std::env::var("LARP_PC_RENDER_RESET_CACHE").is_ok_and(|v| v.trim() == "1") {
                return Ok(false);
            }
            match compiled::reset_cache(folder) {
                Ok(removed) => {
                    tracing::info!(
                        removed,
                        folder = %folder.display(),
                        "PC renderer: reset compiled pipeline cache (LARP_PC_RENDER_RESET_CACHE=1)"
                    );
                    Ok(true)
                }
                Err(why) => {
                    tracing::warn!(
                        why,
                        folder = %folder.display(),
                        "PC renderer: failed to reset compiled pipeline cache; skipping disk cache for this launch"
                    );
                    Err(why)
                }
            }
        })
        .clone()
}

/// What the driver made of pipelines in earlier runs, and what those drew with. Without a folder, or if somebody else is at its files, the renderer
/// does without: all is compiled at its first use.
pub(super) fn kept(device: &ID3D12Device, queue: &ID3D12CommandQueue, folder: Option<&Path>, limit: usize) -> (Option<Compiled>, Option<Drawn>, Vec<Wanted>) {
    let Some(folder) = folder else { return (None, None, Vec::new()) };
    let say = |why: String| tracing::warn!(why, "PC renderer: pipelines are not kept");
    if let Err(why) = reset_cache_once(folder) {
        say(format!("cache reset failed, skipping disk cache: {why}"));
        return (None, None, Vec::new());
    }
    let compiled = compiled::card(device)
        .and_then(|head| Compiled::open(folder, head))
        .map_err(say)
        .ok()
        .and_then(|all| {
            let cache_empty = all.is_empty();
            match sampler_places::hold(device, queue, folder, cache_empty) {
                Ok(()) => Some(all),
                Err(sampler_places::HoldError::Mismatch(why)) => {
                    let suspects = sampler_places::detect_overlays();
                    let _ = CACHE_DISABLED.set(CacheDisabled {
                        reason: why.clone(),
                        suspects: suspects.clone(),
                        folder: folder.to_owned(),
                    });
                    say(why);
                    if suspects.is_empty() {
                        tracing::warn!(
                            folder = %folder.display(),
                            "PC renderer: sampler order mismatch disabled disk shader cache; disable overlays or launch once with LARP_PC_RENDER_RESET_CACHE=1"
                        );
                    } else {
                        let list = suspects.join(", ");
                        tracing::warn!(
                            suspects = %list,
                            folder = %folder.display(),
                            "PC renderer: sampler order mismatch disabled disk shader cache; suspected overlays: {list}; disable overlays or launch once with LARP_PC_RENDER_RESET_CACHE=1"
                        );
                    }
                    None
                }
                Err(sampler_places::HoldError::Other(why)) => {
                    say(why);
                    None
                }
            }
        });
    if compiled.is_some() {
        let off = if card::is_amd() { "stays on for AMD" } else { driver::without_its_own(device) };
        tracing::info!(off, "PC renderer: compiled pipelines are kept in {}; the driver's own cache", folder.display());
    }
    match Drawn::first(folder, limit) {
        Ok((drawn, before)) => (compiled, Some(drawn), before),
        Err(why) => {
            say(why);
            (compiled, None, Vec::new())
        }
    }
}

/// Replaces the engine's graphics functions. On an error the title must not be started: it would draw with half of each.
///
/// # Safety
/// `base` is where the build all of this is for is mapped, for good, and none of its code has run. Behind [`super::card`].
pub unsafe fn install(base: usize, places: &Places) -> Result<(), String> {
    let card::Card { device, graphics, .. } = card::get().ok_or("PC renderer: there is no device")?;
    let device = device.clone();
    let folder = folder(places);
    prepare::before_play(&device, places);
    let most: usize = std::env::var("LARP_PC_RENDER_PIPELINES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or_else(kept_here);
    // Keep only what Programs::ahead will use. Leave the choice to it if an override overflows.
    let limit = most.checked_mul(3).map_or(usize::MAX, |n| n / 4);
    let (compiled, drawn, before) = kept(&device, graphics, folder.as_deref(), limit);
    let pack = Arc::new(Pack::for_device(&places.programs, &device)?);
    let pipelines = Pipelines::with(&device, pack.clone(), PIPELINE_THREADS, compiled)?.at_most(most);
    // SAFETY: the verified title has not started. The device and frame
    // reset hook are known now. Validate the pack before any filter change.
    unsafe { crate::settings::install_raw(base, || super::dlss::raw::prepare(&pipelines)) }?;
    let space = Arc::new(Space::new(&device)?);
    let textures = Arc::new(Textures::new(&device)?);
    let tables = Arc::new(space.near(TABLES)?);
    let files = Files::new(&device)?;
    let views = Views::new(&device, space.clone(), textures.clone(), tables, files.clone())?;
    // A draw waits for its pipeline. What is left out may never come again: the engine fills tables its lighting divides by once, while it
    // starts, and draws into atlases when something appears.
    let wait = wait_of(std::env::var("LARP_PC_RENDER_WAIT").ok().as_deref());
    if wait != WAIT {
        tracing::info!("PC renderer: a draw waits up to {} ms for its pipeline (LARP_PC_RENDER_WAIT), then it is left out", wait.as_millis());
    }
    let programs = Programs::new(pipelines, Box::new(device::program), wait).noted_in(drawn);
    super::clock::start(&device);
    {
        let space = space.clone();
        super::crash::ask(Box::new(move |va| space.what_is(va)));
    }
    let lists = Arc::new(Submission::new(&device, graphics.clone(), space.mapper().clone())?);
    let screen = Arc::new(Screen::new(&device, lists.queue(0).clone(), textures.clone(), Box::new(Asked), |_| window::handle(), crate::panels::over)?);
    // SAFETY: the caller's.
    let engine = unsafe { Engine::at(base) };
    // Collection writes the list but never starts the early compiler.
    let early = soon::on() && !collect::only_collects();
    let met = Arc::new(Met::new(pack, folder.is_some(), early));
    let made: &'static Device = Box::leak(Device::new(Parts {
        objects: Objects::new(lists.clone(), screen.clone(), base),
        writer: Writer::new(views.clone(), engine.views),
        files: files.clone(),
        hears: views.clone(),
        met: met.clone(),
        // SAFETY: as above.
        memory: unsafe { crate::system::allocator(base) },
        pace: Pace::new(frames::most, frames::begins),
    }));
    super::libraries::device_is(made.address());
    let r = Arc::new(Renderer::new(&device, engine, space, textures, views.clone(), programs, lists.clone())?);
    let thread = |name: String, f: Box<dyn FnOnce() + Send>| {
        std::thread::Builder::new().name(name).spawn(f).map(drop).map_err(|e| format!("PC renderer: a thread: {e}"))
    };
    {
        let f = files.clone();
        thread("pc-files".into(), Box::new(move || f.work()))?;
    }
    for i in 0..LOAD_THREADS {
        let f = files.clone();
        thread(format!("pc-loads-{i}"), Box::new(move || f.work_loads()))?;
    }
    // (The functions in place of its streaming name textures by handles, and write views of them without the device.)
    if !handles::answer(files, Writer::new(views, r.engine.views)) {
        return Err("PC renderer: it is there already".into());
    }
    if let Some(folder) = folder {
        let known = known(places);
        if collect::only_collects() {
            let (met, folder) = (met.clone(), folder.clone());
            thread("pc-collects".into(), Box::new(move || collect::until_all_is_named(&met, &folder)))?;
        }
        let met = met.clone();
        thread("pc-met".into(), Box::new(move || met.work(&folder, &known)))?;
    }
    {
        let l = lists.clone();
        thread("pc-landed".into(), Box::new(move || l.work()))?;
        let l = lists.clone();
        thread("pc-lists".into(), Box::new(move || l.make_ready()))?;
    }
    {
        let (r, mapper) = (r.clone(), r.space.mapper().clone());
        thread("pc-memory".into(), Box::new(move || r.space.work()))?;
        thread("pc-mapping".into(), Box::new(move || mapper.work()))?;
    }
    {
        let (r, lists) = (r.clone(), lists.clone());
        let mut last_copy_frame = None;
        let mut tell = std::env::var("LARP_PC_RENDER_LEARN").is_ok_and(|v| v.trim() == "0").then(|| device.clone());
        let mut previous = None;
        let turns = move || {
            loop {
                std::thread::sleep(TURN);
                if let Some(twins) = &r.space.mapper().twins {
                    let frame = r.space.frames();
                    if last_copy_frame.replace(frame) == Some(frame) {
                        twins.retire_completed();
                    }
                }
                driver::warm::adaptive::second(|| r.programs.progress().1 >= 10);
                if let Some(Err(why)) = tell.as_ref().map(driver::learnt_nothing) {
                    tracing::warn!(why, "PC renderer: the driver goes on learning");
                    tell = None;
                }
                // SAFETY: a draw has a pipeline in its list, or is through with it, within microseconds; or the title stands still for good.
                unsafe { r.programs.turn(&|when| lists.through(when)) };
                r.rays.retire_unmapped(|| lists.idle());
                let frame = r.space.frames();
                if previous.replace(frame) == Some(frame) {
                    r.space.retire_unmapped(|| lists.idle());
                }
            }
        };
        thread("pc-pipelines".into(), Box::new(turns))?;
    }
    let caller = r.clone();
    if early && met.soon.install(collect::only_collects(), move |words| caller.programs.soon_and_wait(words)) {
        let r = r.clone();
        thread("pc-soon".into(), Box::new(move || loop {
            met.soon.next().iter().for_each(|words| drop(r.programs.soon(words)));
        }))?;
    }
    {
        let (r, own) = (r.clone(), prepare::own_list(places));
        let folder = places.pipelines.clone();
        let nvidia = card::get().is_some_and(|card| card.nvidia);
        if nvidia {
            driver::warm::start(&folder);
        }
        let probe = nvidia.then(|| Probe::pending(&PROBE));
        let ahead = move || {
            r.programs.ahead(&before);
            let woke = driver::warm::at_startup(nvidia).then(|| {
                if let Some(probe) = &probe {
                    probe.checking();
                }
                driver::wake(&device)
            });
            drop(probe);
            if let Some(woke) = woke {
                match woke {
                    Ok(took) => tracing::info!("PC renderer: the driver's compiler is awake after {:.0} ms", took.as_secs_f64() * 1000.0),
                    Err(why) => tracing::warn!(why, "PC renderer: the driver's compiler was not woken"),
                }
            }
            let weak = Arc::downgrade(&r);
            let adaptive = nvidia && driver::warm::adaptive::start(&folder, move || {
                // The Native progress card counts ten queued pipelines as a batch.
                weak.upgrade().map(|renderer| renderer.programs.progress().1 >= 10)
            });
            let new = match created::read(&own) {
                Ok(data) => {
                    drop(before);
                    r.programs.keep(data)
                }
                Err(_) => 0,
            };
            if new > 0 {
                if adaptive {
                    driver::warm::adaptive::created();
                }
                tracing::info!("PC renderer: {new} pipelines the last runs met are compiled and kept");
            }
            if nvidia && !adaptive {
                driver::warm::observe(&folder);
            }
        };
        thread("pc-ahead".into(), Box::new(ahead))?;
    }
    super::looks::start().map_err(|e| format!("PC renderer: a thread: {e}"))?;
    // SAFETY: as above, and no code of the title runs yet.
    unsafe { hooks::install(base, r, lists, screen, made) }.map_err(|e| format!("PC renderer: {e}"))?;
    tracing::info!("PC renderer: it is in the engine's place");
    Ok(())
}

/// How long a draw waits, by `LARP_PC_RENDER_WAIT`: so many milliseconds. What is no number changes nothing.
fn wait_of(asked: Option<&str>) -> Duration {
    asked.and_then(|v| v.trim().parse().ok()).map_or(WAIT, |ms| Duration::from_millis(ms).min(WAIT_MOST))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probe_ends_on_skip_error_or_unwind() {
        let state = Mutex::new(CacheProbe::Idle);
        for run in [false, true] {
            let result = std::panic::catch_unwind(|| {
                let probe = Probe::pending(&state);
                assert_eq!(*state.lock().unwrap(), CacheProbe::Pending);
                if run {
                    probe.checking();
                    assert!(matches!(*state.lock().unwrap(), CacheProbe::Checking(_)));
                    panic!("mock driver panic");
                }
            });
            assert_eq!(result.is_err(), run);
            assert_eq!(*state.lock().unwrap(), CacheProbe::Idle);
        }
    }

    #[test]
    fn a_draw_waits_as_long_as_it_is_told() {
        assert_eq!([None, Some(""), Some("on"), Some("-1")].map(wait_of), [WAIT; 4]);
        assert_eq!([Some("0"), Some(" 50 "), Some("5000")].map(wait_of), [Duration::ZERO, Duration::from_millis(50), WAIT]);
        assert_eq!(wait_of(Some("99999999")), WAIT_MOST);
    }

    #[test]
    fn a_new_pack_needs_all_that_was_drawn_with_and_a_start_does_not() {
        use super::super::{check_drawn, pack, required::{FILE, TAG, record}};
        let dir = std::env::temp_dir().join(format!("hustler_pc_check_drawn-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("pc")).unwrap();
        let mut mesh = vec![1, 7];
        mesh.extend(33u64.to_le_bytes());
        mesh.push(0);
        std::fs::write(dir.join("pc").join(FILE), [&TAG[..], &record(&mesh, 0)].concat()).unwrap();
        let places = Places { programs: dir.join("render.pack"), pipelines: dir.clone() };
        let log = places.programs.with_extension("pack.log");
        let checks = |programs: &[(u64, u8, u8, Vec<u8>, Vec<u8>)]| {
            std::fs::write(&places.programs, pack::tests::written(programs)).unwrap();
            let pack = pack::Pack::open(&places.programs).unwrap();
            [None, Some(&pack)].map(|new| check_drawn(&places, new))
        };
        let [start, new] = checks(&[]);
        assert_eq!(start, Ok(()));
        assert!(new.unwrap_err().contains("0000000000000021"));
        std::fs::write(&log, "part 000: 512 programs\n0000000000000021: the translator gave up\n").unwrap();
        assert_eq!(checks(&[]), [Ok(()), Ok(())]);
        std::fs::remove_file(&log).unwrap();
        assert_eq!(checks(&[(33, 4, 0, Vec::new(), Vec::new())]), [Ok(()), Ok(())]);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
