// VODKA Continued, 2026-12-27. Native performance advisor (main f71bf6b6).
//! A setting of NVIDIA's driver for this program: more room for programs on the card.
//!
//! The driver keeps settings by program ("profiles", which its control panel shows too). One of them has no name in NVIDIA's own list, [`SETTING`]:
//! the bytes the driver keeps programs in, 512 MiB if nothing is set. It has been seen to crash with that when a program has as many of them as this
//! game. At startup the minimum is chosen from the adapter's dedicated video memory or set through `LARP_PC_NVIDIA_SHADER_HEAP_MB` (512, 768 or
//! 1024 MiB). An invalid override or an unknown automatic tier leaves the profile alone. Only an administrator can write the setting, which persists
//! after this program exits.
use std::env::VarError;
use std::ffi::c_void;
use std::sync::OnceLock;

use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIFactory1};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{s, w};

pub(super) const NVIDIA: u32 = 0x10de;

const SETTING: u32 = 0x001a_bc0f;
const MIB: u32 = 1 << 20;
const DEFAULT_HEAP_MB: u32 = 512;
const LARGE_HEAP_MB: u32 = 1024;
const SMALL_VRAM_MAX: u64 = 4608 * MIB as u64;
const MEDIUM_VRAM_MAX: u64 = 6656 * MIB as u64;
const HEAP_OVERRIDE: &str = "LARP_PC_NVIDIA_SHADER_HEAP_MB";
/// The profile a program without one gets.
const PROFILE: &str = "Hustler";

/// Answers of the driver's that mean something here.
const NO_SUCH_SETTING: i32 = -160;
const NO_SUCH_PROFILE: i32 = -163;
const NO_SUCH_PROGRAM: i32 = -166;
const ADMINISTRATORS_ONLY: i32 = -137;

type Text = [u16; 2048];
type Handle = *mut c_void;

#[repr(C)]
struct Profile {
    version: u32,
    name: Text,
    cards: u32,
    predefined: u32,
    programs: u32,
    settings: u32,
}

#[repr(C)]
struct Program {
    version: u32,
    predefined: u32,
    name: Text,
    friendly: Text,
    launcher: Text,
}

/// (Its values are a number, a text or bytes, whichever is longest.)
#[repr(C)]
struct Setting {
    version: u32,
    name: Text,
    id: u32,
    kind: u32,
    place: u32,
    predefined_now: u32,
    predefined_valid: u32,
    predefined: [u32; 1025],
    value: [u32; 1025],
}

const _: () = assert!(size_of::<Profile>() == 4116 && size_of::<Program>() == 12296 && size_of::<Setting>() == 12320);

/// A structure of the driver's: numbers throughout, with its version (which has its size in it).
fn empty<T>() -> Box<T> {
    // SAFETY: only the three above are made, for which noughts are fine; each begins with its version.
    unsafe {
        let mut new: Box<T> = Box::new(std::mem::zeroed());
        (&raw mut *new).cast::<u32>().write(size_of::<T>() as u32 | 1 << 16);
        new
    }
}

fn text(from: &str) -> Option<Text> {
    let mut to = [0; 2048];
    let mut n = 0;
    for c in from.encode_utf16() {
        *to[..2047].get_mut(n)? = c;
        n += 1;
    }
    Some(to)
}

/// Why it did not work, with the driver's answer if it gave one.
pub(super) struct Refused(pub(super) String, i32);

impl<T: Into<String>> From<T> for Refused {
    fn from(why: T) -> Refused {
        Refused(why.into(), 0)
    }
}

/// The driver's functions, by their numbers.
pub(super) struct Driver(unsafe extern "C" fn(u32) -> *const c_void);

impl Driver {
    pub(super) fn load() -> Result<Driver, Refused> {
        // SAFETY: the driver's library from Windows' folder, for good; its one export has this signature.
        unsafe {
            let library = LoadLibraryExW(w!("nvapi64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).map_err(|e| format!("nvapi64.dll: {e}"))?;
            let query = GetProcAddress(library, s!("nvapi_QueryInterface")).ok_or("nvapi64.dll has no nvapi_QueryInterface")?;
            let driver = Driver(std::mem::transmute::<unsafe extern "system" fn() -> isize, unsafe extern "C" fn(u32) -> *const c_void>(query));
            let begin: unsafe extern "C" fn() -> i32 = driver.get(0x0150_e828)?;
            good(begin(), "NvAPI_Initialize")?;
            Ok(driver)
        }
    }

    /// Function `id`.
    ///
    /// # Safety
    /// `F` is the type of a pointer to it.
    pub(super) unsafe fn get<F: Copy>(&self, id: u32) -> Result<F, Refused> {
        const { assert!(size_of::<F>() == size_of::<*const c_void>()) };
        // SAFETY: the driver's question for its own functions, and the caller's word for the type.
        unsafe {
            let at = (self.0)(id);
            if at.is_null() { Err(format!("the driver has no function {id:#010x}").into()) } else { Ok(std::mem::transmute_copy(&at)) }
        }
    }
}

fn good(answer: i32, what: &str) -> Result<(), Refused> {
    if answer == 0 { Ok(()) } else { Err(Refused(format!("{what}: {answer}"), answer)) }
}

/// NvAPI_SYS_GetDriverAndBranchVersion, in hundredths. No profile changes.
pub(super) fn version() -> Option<u32> {
    let driver = Driver::load().ok()?;
    let mut number = 0;
    let mut branch = [0u8; 64];
    // SAFETY: the NVAPI query takes an NvU32 and an NvAPI_ShortString output.
    unsafe {
        let get: unsafe extern "C" fn(*mut u32, *mut u8) -> i32 = driver.get(0x2926_aaad).ok()?;
        (get(&mut number, branch.as_mut_ptr()) == 0 && number != 0).then_some(number)
    }
}

/// How busy the card was in the last moments, in percent: with everything that draws, not only the game.
pub(super) fn busy() -> Option<f32> {
    #[repr(C)]
    struct States {
        version: u32,
        flags: u32,
        /// For the card's parts, the one that draws first: whether there is a number, and the number.
        parts: [[u32; 2]; 8],
    }
    type Ask = unsafe extern "C" fn(Handle, *mut States) -> i32;
    /// (A card of the driver's is a place in memory.)
    static CARD: OnceLock<Option<(Ask, usize)>> = OnceLock::new();
    let card = || -> Result<(Ask, usize), Refused> {
        let driver = Driver::load()?;
        // SAFETY: the driver's functions as its header has them, with room for as many cards as there can be.
        unsafe {
            let cards: unsafe extern "C" fn(*mut [Handle; 64], *mut u32) -> i32 = driver.get(0xe5ac_921f)?;
            let (mut all, mut n) = ([std::ptr::null_mut(); 64], 0);
            good(cards(&mut all, &mut n), "NvAPI_EnumPhysicalGPUs")?;
            if n != 1 { Err("no unique NVIDIA adapter".into()) } else { Ok((driver.get::<Ask>(0x60de_d2ed)?, all[0] as usize)) }
        }
    };
    let &(ask, of) = CARD.get_or_init(|| card().ok()).as_ref()?;
    let mut states = States { version: size_of::<States>() as u32 | 1 << 16, flags: 0, parts: [[0; 2]; 8] };
    // SAFETY: as above; the structure says its size.
    let answer = unsafe { ask(of as Handle, &mut states) };
    (answer == 0 && states.parts[0][0] & 1 != 0).then_some(states.parts[0][1] as f32)
}

// Smaller heap choices and implicit default handling adapted from trustno1-coder,
// TrustNo1/Darner commit 45745073cf0a, GPL-3.0-or-later.
#[derive(Clone, Copy)]
enum HeapTarget {
    Automatic(u32),
    Override(u32),
}

impl HeapTarget {
    fn minimum_bytes(self) -> u32 {
        match self {
            Self::Automatic(mb) | Self::Override(mb) => mb * MIB,
        }
    }

    fn after(self, before: u32, user_setting: bool) -> u32 {
        let minimum = self.minimum_bytes();
        // On the 768 MiB tier a user-set 512 MiB still counts as a choice. The driver's implicit 512 MiB does not.
        let keep_smaller_choice = matches!(self, Self::Automatic(768)) && user_setting && before == DEFAULT_HEAP_MB * MIB;
        if effective_heap(before) >= minimum || keep_smaller_choice { before } else { minimum }
    }
}

fn effective_heap(bytes: u32) -> u32 {
    if bytes == 0 { DEFAULT_HEAP_MB * MIB } else { bytes }
}

fn heap_override(value: &str) -> Option<u32> {
    match value.trim() {
        "512" => Some(DEFAULT_HEAP_MB),
        "768" => Some(768),
        "1024" => Some(LARGE_HEAP_MB),
        _ => None,
    }
}

fn automatic_heap_mb(memory: u64) -> Option<u32> {
    match memory {
        0 => None,
        ..=SMALL_VRAM_MAX => Some(DEFAULT_HEAP_MB),
        ..=MEDIUM_VRAM_MAX => Some(768),
        _ => Some(LARGE_HEAP_MB),
    }
}

/// A missing description skips one adapter. A broken enumeration leaves the full set of candidates unknown.
fn adapter_heap_mb(mut describe: impl FnMut(u32) -> windows::core::Result<Option<DXGI_ADAPTER_DESC1>>, pinned: Option<&str>) -> Option<u32> {
    let mut tier = None;
    for index in 0.. {
        let desc = match describe(index) {
            Ok(Some(desc)) => desc,
            Ok(None) => continue,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => return tier,
            Err(_) => return None,
        };
        if desc.VendorId != NVIDIA || desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        let Some(candidate) = automatic_heap_mb(desc.DedicatedVideoMemory as u64) else { continue };
        if let Some(pinned) = pinned {
            let luid = desc.AdapterLuid;
            if format!("{:08x}{:08x}", luid.HighPart as u32, luid.LowPart) == pinned {
                return Some(candidate);
            }
            continue;
        }
        // Without a pin, device creation can fall back to another adapter. Only use a tier if all NVIDIA candidates agree.
        if tier.is_some_and(|prior| prior != candidate) {
            return None;
        }
        tier = Some(candidate);
    }
    None
}

fn automatic() -> Option<u32> {
    let pinned = std::env::var("VODKA_NATIVE_ADAPTER").ok();
    // SAFETY: these DXGI calls enumerate adapters and read their descriptions before D3D12 device creation.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        adapter_heap_mb(|index| factory.EnumAdapters1(index).map(|adapter| adapter.GetDesc1().ok()), pinned.as_deref())
    }
}

/// Applies a minimum heap size.
fn set(target: HeapTarget) -> Result<(), Refused> {
    let path = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut whole = path.to_str().and_then(text).ok_or("the program's path is too long for the driver")?;
    let name = path.file_name().and_then(|n| n.to_str()).and_then(text).ok_or("the program's name is too long for the driver")?;
    let driver = Driver::load()?;
    // SAFETY: the driver's functions as its header has them; every pointer is to a value of ours that lives through the call.
    unsafe {
        let open: unsafe extern "C" fn(*mut Handle) -> i32 = driver.get(0x0694_d52e)?;
        let close: unsafe extern "C" fn(Handle) -> i32 = driver.get(0xdad9_cff8)?;
        let mut all: Handle = std::ptr::null_mut();
        good(open(&mut all), "NvAPI_DRS_CreateSession")?;
        let done = in_session(&driver, all, &mut whole, name, target);
        close(all);
        done
    }
}

/// # Safety
/// `all` is an open session.
unsafe fn in_session(driver: &Driver, all: Handle, whole: &mut Text, name: Text, target: HeapTarget) -> Result<(), Refused> {
    // SAFETY: as in `set`.
    unsafe {
        let load: unsafe extern "C" fn(Handle) -> i32 = driver.get(0x375d_bd6b)?;
        let save: unsafe extern "C" fn(Handle) -> i32 = driver.get(0xfcbc_7e14)?;
        let find: unsafe extern "C" fn(Handle, *mut u16, *mut Handle, *mut Program) -> i32 = driver.get(0xeee5_66b2)?;
        let by_name: unsafe extern "C" fn(Handle, *mut u16, *mut Handle) -> i32 = driver.get(0x7e4a_9a0b)?;
        let new_profile: unsafe extern "C" fn(Handle, *mut Profile, *mut Handle) -> i32 = driver.get(0xcc17_6068)?;
        let new_program: unsafe extern "C" fn(Handle, Handle, *mut Program) -> i32 = driver.get(0x4347_a9de)?;
        let read: unsafe extern "C" fn(Handle, Handle, u32, *mut Setting) -> i32 = driver.get(0x73bf_8338)?;
        let write: unsafe extern "C" fn(Handle, Handle, *mut Setting) -> i32 = driver.get(0x577d_d202)?;
        good(load(all), "NvAPI_DRS_LoadSettings")?;
        let mut profile: Handle = std::ptr::null_mut();
        let found = find(all, whole.as_mut_ptr(), &mut profile, &mut *empty::<Program>());
        let new = found == NO_SUCH_PROGRAM;
        if new && target.after(0, false) == 0 {
            tracing::info!("PC renderer: NVIDIA shader heap, NO_SUCH_PROGRAM, assuming the {DEFAULT_HEAP_MB} MiB default. No profile queried or saved");
            return Ok(());
        }
        if new {
            let mut ours = text(PROFILE).ok_or("a name")?;
            let there = by_name(all, ours.as_mut_ptr(), &mut profile);
            if there == NO_SUCH_PROFILE {
                let mut made = empty::<Profile>();
                made.name = ours;
                good(new_profile(all, &mut *made, &mut profile), "NvAPI_DRS_CreateProfile")?;
            } else {
                good(there, "NvAPI_DRS_FindProfileByName")?;
            }
            let mut program = empty::<Program>();
            program.name = name;
            good(new_program(all, profile, &mut *program), "NvAPI_DRS_CreateApplication")?;
        } else {
            good(found, "NvAPI_DRS_FindApplicationByName")?;
        }
        let mut setting = empty::<Setting>();
        let (before, user_setting) = match read(all, profile, SETTING, &mut *setting) {
            NO_SUCH_SETTING => {
                tracing::info!("PC renderer: NVIDIA shader heap was unset in the queried profile, default {DEFAULT_HEAP_MB} MiB");
                (0, false)
            }
            answer => {
                good(answer, "NvAPI_DRS_GetSetting")?;
                tracing::info!("PC renderer: NVIDIA shader heap queried before the request: {} bytes ({} MiB effective)", setting.value[0], effective_heap(setting.value[0]) / MIB);
                (setting.value[0], setting.predefined_now == 0)
            }
        };
        crate::session::room_for_programs(before);
        persist_heap(before, target.after(before, user_setting), new, |now| {
            let mut setting = empty::<Setting>();
            (setting.id, setting.value[0]) = (SETTING, now);
            good(write(all, profile, &mut *setting), "NvAPI_DRS_SetSetting")
        }, || good(save(all), "NvAPI_DRS_SaveSettings"))
    }
}

fn persist_heap(
    before: u32, now: u32, new_program: bool,
    write: impl FnOnce(u32) -> Result<(), Refused>, save: impl FnOnce() -> Result<(), Refused>,
) -> Result<(), Refused> {
    if now != before {
        write(now)?;
    }
    if new_program || now != before {
        save()?;
        tracing::info!("PC renderer: saved NVIDIA shader heap {} MiB, effective by the next start", effective_heap(now) / MIB);
    } else {
        tracing::info!("PC renderer: NVIDIA shader heap unchanged at {} MiB, nothing saved", effective_heap(now) / MIB);
    }
    Ok(())
}

/// Before the device is made: the setting is there from here on. If it cannot be, the game runs all the same, and the log says what to do. (Test
/// programs leave the driver's settings alone.)
pub(super) fn ask_for_room() {
    if cfg!(test) {
        return;
    }
    request_heap(std::env::var(HEAP_OVERRIDE), automatic, apply_heap);
}

fn request_heap(value: Result<String, VarError>, automatic: impl FnOnce() -> Option<u32>, apply: impl FnOnce(HeapTarget)) {
    let target = match value {
        Err(VarError::NotPresent) => {
            let Some(mb) = automatic() else {
                tracing::warn!("PC renderer: NVIDIA shader heap tier unknown or ambiguous. Leaving the NVIDIA profile unchanged");
                return;
            };
            tracing::info!("PC renderer: detected NVIDIA shader heap tier {mb} MiB");
            HeapTarget::Automatic(mb)
        }
        Ok(raw) => {
            let Some(mb) = heap_override(&raw) else {
                tracing::warn!("PC renderer: invalid {HEAP_OVERRIDE}, expected 512, 768 or 1024. Leaving the NVIDIA profile unchanged");
                return;
            };
            HeapTarget::Override(mb)
        }
        Err(VarError::NotUnicode(_)) => {
            tracing::warn!("PC renderer: {HEAP_OVERRIDE} is not Unicode. Leaving the NVIDIA profile unchanged");
            return;
        }
    };
    apply(target);
}

fn apply_heap(target: HeapTarget) {
    let source = match target {
        HeapTarget::Automatic(_) => "automatic",
        HeapTarget::Override(_) => HEAP_OVERRIDE,
    };
    tracing::info!("PC renderer: requested NVIDIA shader heap minimum {} MiB ({source})", target.minimum_bytes() / MIB);
    match set(target) {
        Ok(()) => {}
        Err(Refused(why, ADMINISTRATORS_ONLY)) => tracing::warn!(
            "PC renderer: the driver should keep more room for this program's programs, and only an administrator may say so ({why}): start it as administrator once, or put \
             {:#010x} into setting {SETTING:#010x} of its profile", target.minimum_bytes()
        ),
        Err(Refused(why, _)) => tracing::warn!("PC renderer: the driver could not be asked to keep more room for this program's programs: {why}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::LUID;

    #[test]
    fn the_automatic_heap_uses_the_exact_dedicated_memory_boundaries() {
        let mib = u64::from(MIB);
        assert_eq!(automatic_heap_mb(0), None);
        assert_eq!(automatic_heap_mb(4608 * mib), Some(512));
        assert_eq!(automatic_heap_mb(4608 * mib + 1), Some(768));
        assert_eq!(automatic_heap_mb(6656 * mib), Some(768));
        assert_eq!(automatic_heap_mb(6656 * mib + 1), Some(1024));
    }

    fn adapter(id: u32, memory_mb: usize) -> DXGI_ADAPTER_DESC1 {
        DXGI_ADAPTER_DESC1 {
            VendorId: NVIDIA, AdapterLuid: LUID { HighPart: 0, LowPart: id }, DedicatedVideoMemory: memory_mb * MIB as usize,
            ..Default::default()
        }
    }

    // None stands for a failed GetDesc1. Only the end of the list yields DXGI_ERROR_NOT_FOUND.
    fn mock_dxgi(adapters: &[Option<DXGI_ADAPTER_DESC1>], pinned: Option<&str>) -> Option<u32> {
        adapter_heap_mb(|index| adapters.get(index as usize).copied().ok_or_else(|| DXGI_ERROR_NOT_FOUND.into()), pinned)
    }

    #[test]
    fn the_adapter_tier_follows_the_pin_or_a_common_nvidia_tier() {
        let small = Some(adapter(1, 4096));
        let medium = Some(adapter(2, 6144));
        let other = Some(DXGI_ADAPTER_DESC1 { VendorId: 0x1002, ..adapter(3, 8192) });
        let software = Some(DXGI_ADAPTER_DESC1 { Flags: DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32, ..adapter(4, 8192) });
        assert_eq!(mock_dxgi(&[other, small, software], None), Some(512));
        assert_eq!(mock_dxgi(&[small, Some(adapter(5, 4096))], None), Some(512));
        assert_eq!(mock_dxgi(&[small, medium], None), None);
        assert_eq!(mock_dxgi(&[medium, small], None), None);
        assert_eq!(mock_dxgi(&[small, medium], Some("0000000000000001")), Some(512));
        assert_eq!(mock_dxgi(&[small, medium], Some("0000000000000002")), Some(768));
        assert_eq!(mock_dxgi(&[small, other], Some("0000000000000003")), None);
        assert_eq!(mock_dxgi(&[small], Some("0000000000000004")), None);
    }

    #[test]
    fn an_unreadable_description_does_not_discard_a_known_tier() {
        let medium = Some(adapter(2, 6144));
        assert_eq!(mock_dxgi(&[None, medium, None], None), Some(768));
        assert_eq!(mock_dxgi(&[None, medium], Some("0000000000000002")), Some(768));
        assert_eq!(mock_dxgi(&[Some(adapter(1, 0)), medium], Some("0000000000000001")), None);
        assert_eq!(mock_dxgi(&[Some(adapter(1, 4096)), None, medium], None), None);
        let incomplete = adapter_heap_mb(|index| {
            if index == 0 { Ok(medium) } else { Err(windows::Win32::Foundation::E_FAIL.into()) }
        }, None);
        assert_eq!(incomplete, None);
    }

    #[derive(Default)]
    struct MockProfile {
        bytes: u32,
        set_calls: usize,
        save_calls: usize,
    }

    impl MockProfile {
        fn launch(&mut self, adapters: &[Option<DXGI_ADAPTER_DESC1>], pinned: Option<&str>) -> Option<u32> {
            let mut requested = None;
            request_heap(Err(VarError::NotPresent), || mock_dxgi(adapters, pinned), |target| {
                requested = Some(target.minimum_bytes() / MIB);
                let now = target.after(self.bytes, self.bytes != 0);
                let result = persist_heap(self.bytes, now, false, |bytes| {
                    self.set_calls += 1;
                    self.bytes = bytes;
                    Ok(())
                }, || {
                    self.save_calls += 1;
                    Ok(())
                });
                assert!(result.is_ok());
            });
            requested
        }
    }

    #[test]
    fn unknown_or_ambiguous_memory_never_writes_the_profile() {
        let mut profile = MockProfile::default();
        let small = Some(adapter(1, 4096));
        let medium = Some(adapter(2, 6144));
        assert_eq!(profile.launch(&[], None), None);
        assert_eq!(profile.launch(&[None], None), None);
        assert_eq!(profile.launch(&[Some(adapter(1, 0))], None), None);
        assert_eq!(profile.launch(&[small, medium], None), None);
        assert_eq!((profile.bytes, profile.set_calls, profile.save_calls), (0, 0, 0));
        assert_eq!(profile.launch(&[small, medium], Some("0000000000000002")), Some(768));
        assert_eq!((profile.bytes, profile.set_calls, profile.save_calls), (768 * MIB, 1, 1));
    }

    #[test]
    fn a_missing_reading_between_launches_does_not_raise_the_saved_minimum() {
        let mut profile = MockProfile::default();
        let medium = Some(adapter(2, 6144));
        for (description, expected) in [(medium, Some(768)), (None, None), (medium, Some(768))] {
            assert_eq!(profile.launch(&[description], None), expected);
            assert_eq!((profile.bytes, profile.set_calls, profile.save_calls), (768 * MIB, 1, 1));
        }
    }

    #[test]
    fn the_override_accepts_only_supported_heap_sizes() {
        assert_eq!(["512", " 768 ", "1024"].map(heap_override), [Some(512), Some(768), Some(1024)]);
        for invalid in ["", "0", "auto", "511", "513", "2048", "512 MiB", "-512"] {
            assert_eq!(heap_override(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn an_invalid_override_skips_adapter_selection_and_profile_writes() {
        use std::os::windows::ffi::OsStringExt;
        let non_unicode = std::ffi::OsString::from_wide(&[0xd800]);
        for value in [Ok("768 MiB".into()), Ok(String::new()), Err(VarError::NotUnicode(non_unicode))] {
            request_heap(value, || panic!("selected an automatic tier"), |_| panic!("attempted to update the profile"));
        }
    }

    #[test]
    fn only_an_absent_override_selects_the_automatic_tier() {
        let mut applied = None;
        request_heap(Err(VarError::NotPresent), || Some(768), |target| applied = Some(target));
        assert!(matches!(applied, Some(HeapTarget::Automatic(768))));
        request_heap(Ok("512".into()), || panic!("ignored the override"), |target| applied = Some(target));
        assert!(matches!(applied, Some(HeapTarget::Override(512))));
    }

    #[test]
    fn the_heap_minimum_preserves_defaults_and_user_choices_when_sufficient() {
        let mib = |mb| mb * MIB;
        assert_eq!(HeapTarget::Automatic(512).after(0, false), 0);
        assert_eq!(HeapTarget::Override(512).after(0, false), 0);
        assert_eq!(effective_heap(0), mib(512));
        assert_eq!(HeapTarget::Automatic(768).after(0, false), mib(768));
        assert_eq!(HeapTarget::Automatic(768).after(mib(512), false), mib(768));
        assert_eq!(HeapTarget::Automatic(768).after(mib(512), true), mib(512));
        assert_eq!(HeapTarget::Automatic(768).after(mib(768), true), mib(768));
        assert_eq!(HeapTarget::Override(768).after(mib(512), true), mib(768));
        assert_eq!(HeapTarget::Automatic(1024).after(mib(768), true), mib(1024));
        assert_eq!(HeapTarget::Override(1024).after(mib(768), true), mib(1024));
        assert_eq!(HeapTarget::Override(512).after(mib(768), true), mib(768));
        assert_eq!(HeapTarget::Automatic(1024).after(mib(2048), false), mib(2048));
    }

    #[test]
    fn the_drivers_structures_say_their_size_and_names_end() {
        assert_eq!((empty::<Profile>().version, empty::<Program>().version, empty::<Setting>().version), (0x1_1014, 0x1_3008, 0x1_3020));
        assert_eq!(text("ab").unwrap()[..3], [97, 98, 0]);
        assert_eq!(text(&"x".repeat(2047)).unwrap()[2045..], [120, 120, 0]);
        assert!(text(&"x".repeat(2048)).is_none());
    }
}
