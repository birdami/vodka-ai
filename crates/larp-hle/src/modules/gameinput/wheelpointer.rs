// VODKA Continued, 2026-12-28. Point at the weapon wheel's boxes with the mouse, in both renderers.
//! The mouse pointer on the title's weapon wheel, the loadout. The title has no
//! pointer there and reads only where the right stick points. So the Windows
//! arrow shows over the wheel, and the stick points at the box nearest to it.
//!
//! The idea and the measured places of the boxes come from PengVIn by joshdude
//! (GPL-3.0), commit 868b0c8, `pengvin-hle/src/modules/gameinput/mouse.rs`.

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, POINT, RECT};
use windows_sys::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

fn cursor_override(value: Option<&str>) -> Option<bool> {
    match value?.trim().to_ascii_lowercase().as_str() {
        "0" | "false" | "off" | "no" => Some(false),
        "1" | "true" | "on" | "yes" => Some(true),
        _ => None,
    }
}

fn native_controls(name: &str) -> bool {
    // Tool Help gives us just the basename. Both patterns also match the jf prefix.
    let name = name.to_ascii_lowercase();
    (name.ends_with(".dll") || name.ends_with(".asi"))
        && (name.contains("pc-native-controls") || name.contains("pc_native_controls"))
}

fn loaded_module_matches(matches: fn(&str) -> bool) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, INVALID_HANDLE_VALUE};

    // Neither input crate enables the windows-sys ToolHelp bindings.
    const TH32CS_SNAPMODULE: u32 = 8;
    #[repr(C)]
    struct ModuleEntry32W {
        size: u32,
        module_id: u32,
        process_id: u32,
        global_usage: u32,
        process_usage: u32,
        base: *mut u8,
        base_size: u32,
        module: HMODULE,
        name: [u16; 256],
        path: [u16; 260],
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> HANDLE;
        fn Module32FirstW(snapshot: HANDLE, entry: *mut ModuleEntry32W) -> i32;
        fn Module32NextW(snapshot: HANDLE, entry: *mut ModuleEntry32W) -> i32;
    }

    // SAFETY: Snapshot our own process, passing a sized MODULEENTRY32W with
    // valid zero values for all fields. Close the handle even on a match.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPMODULE, std::process::id());
        if snapshot == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut entry: ModuleEntry32W = std::mem::zeroed();
        entry.size = size_of::<ModuleEntry32W>() as u32;
        let mut more = Module32FirstW(snapshot, &mut entry);
        while more != 0 {
            let len = entry
                .name
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.name.len());
            if matches(&String::from_utf16_lossy(&entry.name[..len])) {
                break;
            }
            more = Module32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        more != 0
    }
}

enum ModCheck {
    Unknown,
    Absent(Instant),
    Found,
}

impl ModCheck {
    fn detected(&mut self, now: Instant, scan: impl FnOnce() -> bool) -> bool {
        match self {
            Self::Found => return true,
            Self::Absent(last) if now.duration_since(*last) < Duration::from_secs(2) => {
                return false;
            }
            _ => {}
        }
        if scan() {
            *self = Self::Found;
            tracing::info!(
                "PC Native Controls detected, disabling the built-in weapon wheel cursor"
            );
            true
        } else {
            *self = Self::Absent(now);
            false
        }
    }
}

/// A mod can load after startup. Only check while the wheel is in use.
pub(super) fn enabled() -> bool {
    static OVERRIDE: OnceLock<Option<bool>> = OnceLock::new();
    static CHECK: Mutex<ModCheck> = Mutex::new(ModCheck::Unknown);
    let setting = OVERRIDE
        .get_or_init(|| cursor_override(std::env::var("LARP_WEAPON_WHEEL_CURSOR").ok().as_deref()));
    setting.unwrap_or_else(|| {
        let mut check = CHECK.lock().unwrap_or_else(|e| e.into_inner());
        !check.detected(Instant::now(), || loaded_module_matches(native_controls))
    })
}

/// The boxes' middles from the wheel's, in heights of a 16:9 picture, y down.
/// Box k is where the stick points at k times 45°, counter-clockwise from the right.
const BOXES: [(f32, f32); 8] = [
    (0.269, 0.0),
    (0.214, -0.149),
    (0.0, -0.250),
    (-0.214, -0.149),
    (-0.269, 0.0),
    (-0.214, 0.150),
    (0.0, 0.252),
    (0.214, 0.150),
];
/// The wheel sits this much above the picture's middle.
const RAISED: f32 = 0.0124;
/// Nearer to the wheel's middle than this the pointer picks nothing. (The
/// nearest box begins at 0.15.)
const INNER: f32 = 0.08;

/// The arrow shows over the wheel now.
static SHOWN: AtomicBool = AtomicBool::new(false);

pub(super) fn shown() -> bool {
    SHOWN.load(Relaxed)
}

fn show(hwnd: HWND, on: bool) {
    if SHOWN.swap(on, Relaxed) == on || hwnd.is_null() {
        return;
    }
    // Windows asks for the cursor only as the mouse moves. Ask now.
    let mut at = POINT::default();
    // SAFETY: plain queries, and a message to a window of this process.
    unsafe {
        if wm::GetCursorPos(&mut at) != 0 && wm::WindowFromPoint(at) == hwnd {
            wm::PostMessageW(hwnd, wm::WM_SETCURSOR, hwnd as usize, wm::HTCLIENT as isize);
        }
    }
}

/// The wheel's middle and the height it is measured in, in a client area of `size`.
fn wheel((width, height): (i32, i32)) -> ((f32, f32), f32) {
    let (width, height) = (width as f32, height as f32);
    let unit = height.min(width * 9.0 / 16.0);
    ((width / 2.0, height / 2.0 - RAISED * unit), unit)
}

/// Where the right stick points for a pointer at `at` (y up, as the stick has it).
fn stick(at: (i32, i32), size: (i32, i32)) -> [f32; 2] {
    let (middle, unit) = wheel(size);
    let (x, y) = ((at.0 as f32 - middle.0) / unit, (at.1 as f32 - middle.1) / unit);
    if x.hypot(y) < INNER {
        return [0.0; 2];
    }
    let toward = |(bx, by): (f32, f32)| (x * bx + y * by) / bx.hypot(by);
    let k = (0..BOXES.len()).max_by(|&a, &b| toward(BOXES[a]).total_cmp(&toward(BOXES[b]))).unwrap_or(0);
    let (sin, cos) = (k as f32 * std::f32::consts::FRAC_PI_4).sin_cos();
    [cos, sin]
}

fn size(hwnd: HWND) -> Option<(i32, i32)> {
    let mut rect = RECT::default();
    // SAFETY: a plain query.
    (unsafe { wm::GetClientRect(hwnd, &mut rect) } != 0 && rect.right > 0 && rect.bottom > 0)
        .then_some((rect.right, rect.bottom))
}

fn pointer(hwnd: HWND) -> Option<(i32, i32)> {
    let mut at = POINT::default();
    // SAFETY: plain queries.
    (unsafe { wm::GetCursorPos(&mut at) != 0 && ScreenToClient(hwnd, &mut at) != 0 }).then_some((at.x, at.y))
}

/// Each opening starts with the pointer in the wheel's middle, where nothing is picked.
fn to_the_middle(hwnd: HWND, size: (i32, i32)) {
    let (middle, _) = wheel(size);
    let mut at = POINT { x: middle.0 as i32, y: middle.1 as i32 };
    // SAFETY: the window's own place on the screen, and the cursor put there.
    unsafe {
        if ClientToScreen(hwnd, &mut at) != 0 {
            wm::SetCursorPos(at.x, at.y);
        }
    }
}

#[derive(Default)]
pub(super) struct WheelPointer {
    open: bool,
    /// The mouse picks, not a controller.
    used: bool,
    last: Option<(i32, i32)>,
}

impl WheelPointer {
    /// One poll with the wheel open: where the right stick points. `keys` is
    /// whether the keyboard or mouse was used last, `pad` whether a
    /// controller's right stick is being moved.
    pub(super) fn poll(&mut self, hwnd: HWND, keys: bool, pad: bool) -> [f32; 2] {
        let Some(size) = size(hwnd) else { return [0.0; 2] };
        if !self.open {
            to_the_middle(hwnd, size);
            *self = Self { open: true, used: keys, last: pointer(hwnd) };
        }
        let picked = pointer(hwnd).map_or([0.0; 2], |at| self.step(at, size, pad));
        show(hwnd, self.used);
        picked
    }

    /// A controller keeps the wheel until the mouse moves again.
    fn step(&mut self, at: (i32, i32), size: (i32, i32), pad: bool) -> [f32; 2] {
        let moved = self.last.replace(at).is_some_and(|last| last != at);
        self.used = !pad && (self.used || moved);
        if self.used { stick(at, size) } else { [0.0; 2] }
    }

    pub(super) fn close(&mut self, hwnd: HWND) {
        *self = Self::default();
        show(hwnd, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_cursor_override_accepts_switches_and_defaults_to_detection() {
        for value in ["0", " false ", "OFF", "No"] {
            assert_eq!(cursor_override(Some(value)), Some(false));
        }
        for value in ["1", " TrUe ", "ON", "yes"] {
            assert_eq!(cursor_override(Some(value)), Some(true));
        }
        for value in [None, Some(""), Some("  "), Some("automatic"), Some("2")] {
            assert_eq!(cursor_override(value), None);
        }
    }

    #[test]
    fn recognizes_native_controls_dll_and_asi_variants() {
        for name in [
            "jf-pc-native-controls.dll",
            "JF_PC_NATIVE_CONTROLS.ASI",
            "pc-native-controls.dll",
            "pc_native_controls-v2.dll",
        ] {
            assert!(native_controls(name), "{name}");
        }
        for name in [
            "kernel32.dll",
            "controls.asi",
            "native-controls.dll",
            "pc-native-controls.exe",
        ] {
            assert!(!native_controls(name), "{name}");
        }
    }

    #[test]
    fn module_snapshot_reads_basenames_from_this_process() {
        assert!(loaded_module_matches(
            |name| name.eq_ignore_ascii_case("kernel32.dll")
        ));
    }

    #[test]
    fn late_mod_load_is_detected_once_without_scanning_each_poll() {
        let now = Instant::now();
        let mut check = ModCheck::Unknown;
        assert!(!check.detected(now, || false));
        assert!(!check.detected(now + Duration::from_secs(1), || panic!("early rescan")));
        assert!(check.detected(now + Duration::from_secs(2), || true));
        assert!(check.detected(now + Duration::from_secs(10), || panic!("already found")));
    }

    fn direction(k: usize) -> [f32; 2] {
        let (sin, cos) = (k as f32 * std::f32::consts::FRAC_PI_4).sin_cos();
        [cos, sin]
    }

    #[test]
    fn every_box_is_picked_all_over_and_beyond_it_at_every_shape_of_screen() {
        for size in [(1280, 720), (1920, 1080), (1920, 1200), (2560, 1440), (3440, 1440), (3840, 2160), (5120, 1440)] {
            let (middle, unit) = wheel(size);
            let at = |x: f32, y: f32| ((middle.0 + x * unit) as i32, (middle.1 + y * unit) as i32);
            for (k, (x, y)) in BOXES.into_iter().enumerate() {
                // (Nearly the whole box: 0.175 wide and 0.112 high.)
                for (dx, dy) in [(0.0, 0.0), (-0.08, 0.0), (0.08, 0.0), (0.0, -0.05), (0.0, 0.05)] {
                    assert_eq!(stick(at(x + dx, y + dy), size), direction(k), "box {k} at {size:?}");
                }
                assert_eq!(stick(at(x * 1.6, y * 1.6), size), direction(k), "beyond box {k} at {size:?}");
            }
            assert_eq!(stick(at(0.0, 0.0), size), [0.0; 2]);
            assert_eq!(stick(at(0.05, -0.05), size), [0.0; 2]);
        }
    }

    #[test]
    fn a_controller_keeps_the_wheel_until_the_mouse_moves() {
        let size = (1920, 1080);
        let (right, up) = ((1300, 526), (960, 200));
        // Opened with a controller: a mouse at rest picks nothing.
        let mut wheel = WheelPointer { open: true, used: false, last: Some(right) };
        assert_eq!(wheel.step(right, size, false), [0.0; 2]);
        assert!(!wheel.used);
        assert_eq!(wheel.step(up, size, false), direction(2));
        // At rest the box stays picked.
        assert_eq!(wheel.step(up, size, false), direction(2));
        // The stick takes over, and the resting mouse does not take it back.
        assert_eq!(wheel.step(up, size, true), [0.0; 2]);
        assert_eq!(wheel.step(up, size, false), [0.0; 2]);
        assert_eq!(wheel.step(right, size, false), direction(0));
        // Opened with the keyboard: the arrow shows at once.
        let mut wheel = WheelPointer { open: true, used: true, last: Some((960, 526)) };
        assert_eq!(wheel.step((960, 526), size, false), [0.0; 2]);
        assert!(wheel.used);
    }
}
