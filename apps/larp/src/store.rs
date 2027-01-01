
use larp_hle::modules::xstore::commerce;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Mutex;

const BUILD: &str = "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93";


fn store_dir() -> Option<std::path::PathBuf> {
    if let Ok(dir) = std::env::var("LARP_STORE_DIR") {
        if !dir.is_empty() {
            return Some(dir.into());
        }
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|p| p.to_path_buf()))
}

fn offline_feed(dir: &std::path::Path, value: &serde_json::Value) -> (Vec<u8>, bool) {
    use std::io::Read;
    let expected = commerce::build(value);
    let mut bytes = Vec::new();
    if let Ok(file) = std::fs::File::open(dir.join(commerce::FILE))
        && file
            .take(expected.len() as u64 + 1)
            .read_to_end(&mut bytes)
            .is_ok()
        && bytes == expected
    {
        return (bytes, true);
    }
    (expected, false)
}

static CATALOG_XML: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

fn catalog_xml() -> &'static [u8] {
    CATALOG_XML.get_or_init(|| {
        let Some(dir) = store_dir() else {
            tracing::warn!("store commerce: no store dir, injecting empty catalog");
            return commerce::EMPTY.to_vec();
        };
        let path = dir.join("catalog.json");
        let Ok(body) = std::fs::read_to_string(&path) else {
            tracing::warn!(
                path = %path.display(),
                "store commerce: catalog.json missing, injecting empty catalog"
            );
            return commerce::EMPTY.to_vec();
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) else {
            tracing::warn!(
                path = %path.display(),
                "store commerce: catalog.json is not valid JSON, injecting empty catalog"
            );
            return commerce::EMPTY.to_vec();
        };
        let (xml, from_file) = offline_feed(&dir, &value);
        let path = if from_file { dir.join(commerce::FILE) } else { path };
        tracing::info!(
            path = %path.display(),
            bytes = xml.len(),
            from_file,
            "store commerce: catalog XML selected"
        );
        xml
    })
}


const CODE_PRODUCER: larp_game::CodePatch = larp_game::CodePatch {
    name: "store service code zeroed",
    rva: 0x220D570,
    expect: &[0x03, 0x47, 0x04],
    write: &[0x31, 0xC0, 0x90],
};


const STORE_LOOP_DEFAULT: larp_game::CodePatch = larp_game::CodePatch {
    name: "store loop default code zeroed",
    rva: 0x40EC681,
    expect: &[0xB8, 0x00, 0x00, 0x01, 0x44],
    write: &[0xB8, 0x00, 0x00, 0x00, 0x00],
};


const ALERT_INSERT: larp_game::CodePatch = larp_game::CodePatch {
    name: "alert manager insert killed (no error banners)",
    rva: 0x2359100,
    expect: &[0x41, 0x57, 0x41],
    write: &[0x31, 0xC0, 0xC3],
};


const FLAG_FORCE_DISPLAY: larp_game::CodePatch = larp_game::CodePatch {
    name: "xml item +0x88 forced to display (3)",
    rva: 0x3DDB163,
    expect: &[0x24, 0xFB],
    write: &[0xB0, 0x03],
};


const BUILDER_FLAG_GATE: larp_game::CodePatch = larp_game::CodePatch {
    name: "tile builder +0x88 gate removed",
    rva: 0x3EC3349,
    expect: &[0x44, 0x20, 0xC1],
    write: &[0x90, 0x90, 0x90],
};


const SETTER_RVA: usize = 0x1C8CAA0;
const SETTER_ENTRY: &[u8] = &[
    0x41, 0x57, 
    0x41, 0x56, 
    0x41, 0x54, 
    0x56, 
    0x57, 
    0x55, 
    0x53, 
    0x48, 0x83, 0xEC, 0x30, 
];


static ORIG_SET_IMAGE_PATH: AtomicUsize = AtomicUsize::new(0);


extern "system" fn hook_set_image_path(
    parent: usize,
    flags: u32,
    path: *const std::os::raw::c_char,
    extra: u32,
    arg5: u16,
    arg6: *const std::os::raw::c_void,
    arg7: *const std::os::raw::c_void,
) -> i32 {
    if !path.is_null() {
        
        let s = unsafe { std::ffi::CStr::from_ptr(path) }.to_string_lossy();
        tracing::info!(path = %s, flags, extra, arg5, "store img: path");
    }
    let orig = ORIG_SET_IMAGE_PATH.load(Ordering::Acquire);
    if orig == 0 {
        return 0;
    }
    type SetImagePath = extern "system" fn(
        usize,
        u32,
        *const std::os::raw::c_char,
        u32,
        u16,
        *const std::os::raw::c_void,
        *const std::os::raw::c_void,
    ) -> i32;
    let f: SetImagePath = unsafe { std::mem::transmute(orig) };
    
    f(parent, flags, path, extra, arg5, arg6, arg7)
}


const SCHEDULER_RVA: usize = 0x3EC6A30;
const SCHEDULER_ENTRY: &[u8] = &[
    0x41, 0x57, 
    0x41, 0x56, 
    0x41, 0x55, 
    0x41, 0x54, 
    0x56, 
    0x57, 
    0x55, 
    0x53, 
    0x48, 0x83, 0xEC, 0x48, 
];

static SCHEDULER_BASE: AtomicUsize = AtomicUsize::new(0);
static ORIG_IMAGE_SCHEDULER: AtomicUsize = AtomicUsize::new(0);
static LAST_REQUESTS: Mutex<Vec<(u32, String)>> = Mutex::new(Vec::new());


unsafe fn log_requests(base: usize) {

    unsafe {
        let count = std::ptr::read_unaligned((base + 0x098F9BE8) as *const u16) as usize;
        let array = std::ptr::read_unaligned((base + 0x098F9BE0) as *const u64) as *const u64;
        if array.is_null() || count == 0 {
            return;
        }
        let count = count.min(256);
        let mut current: Vec<(u32, String)> = Vec::with_capacity(count);
        for i in 0..count {
            let req = std::ptr::read_unaligned(array.add(i));
            if req == 0 {
                continue;
            }
            let id = std::ptr::read_unaligned(req as *const u32);
            let parent = std::ptr::read_unaligned((req + 0x18) as *const u64);

            let path = if parent == 0 {
                String::from("(no parent)")
            } else {
                let ptr_field = std::ptr::read_unaligned((parent + 0x298) as *const u64);
                let inline = (parent + 0x298) as usize;
                let flag = std::ptr::read_unaligned((parent + 0x2A7) as *const i8);
                let s = if flag < 0 {
                    inline
                } else if ptr_field != 0 {
                    ptr_field as usize
                } else {
                    inline
                };
                
                std::ffi::CStr::from_ptr(s as *const std::os::raw::c_char)
                    .to_string_lossy()
                    .into_owned()
            };
            current.push((id, path));
        }
        let mut last = LAST_REQUESTS.lock().unwrap_or_else(|e| e.into_inner());
        if current != *last {
            tracing::info!(count = current.len(), "store img: scheduler list changed");
            for (id, path) in &current {
                if !last.contains(&(*id, path.clone())) {
                    tracing::info!(id, path = %path, "store img: request");
                }
            }
            *last = current;
        }
    }
}


extern "system" fn hook_image_scheduler() {
    let base = SCHEDULER_BASE.load(Ordering::Acquire);
    if base != 0 {

        unsafe { log_requests(base) };
    }
    let orig = ORIG_IMAGE_SCHEDULER.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type Scheduler = extern "system" fn();
    let f: Scheduler = unsafe { std::mem::transmute(orig) };
    
    f()
}


const COMMERCE_RVA: usize = 0x3EBD8E0;
const COMMERCE_ENTRY: &[u8] = &[
    0x41, 0x57, 
    0x41, 0x56, 
    0x41, 0x54, 
    0x56, 
    0x57, 
    0x55, 
    0x53, 
    0x48, 0x81, 0xEC, 0x90, 0x00, 0x00, 0x00, 
];


static ORIG_COMMERCE_OPEN: AtomicUsize = AtomicUsize::new(0);

static OPEN_BASE: AtomicUsize = AtomicUsize::new(0);




type TitleAlloc = extern "system" fn(size: usize) -> usize;

extern "system" fn hook_commerce_open(
    path_obj: usize,
    path: *const std::os::raw::c_char,
    arg3: u32,
    arg4: u32,
    arg5: u64,
    arg6: u16,
    path_obj2: usize,
    arg8a: u64,
    arg8b: u64,
    arg9: usize,
) -> u8 {
    
    let path_s = if path.is_null() {
        String::from("(null)")
    } else {
        
        unsafe { std::ffi::CStr::from_ptr(path) }
            .to_string_lossy()
            .into_owned()
    };
    let base = OPEN_BASE.load(Ordering::Acquire);
    
    
    
    let comm = arg9.wrapping_sub(0x40);
    let kind = if base != 0 {
        
        unsafe { std::ptr::read_unaligned(comm as *const u32) }
    } else {
        u32::MAX
    };
    type CommerceOpen = extern "system" fn(
        usize,
        *const std::os::raw::c_char,
        u32,
        u32,
        u64,
        u16,
        usize,
        u64,
        u64,
        usize,
    ) -> u8;
    let orig = ORIG_COMMERCE_OPEN.load(Ordering::Acquire);
    if base != 0 && kind < 4 {
        
        
        
        if orig != 0 {
            let f: CommerceOpen = unsafe { std::mem::transmute(orig) };
            
            let r = f(path_obj, path, arg3, arg4, arg5, arg6, path_obj2, arg8a, arg8b, arg9);
            if r == 1 {
                tracing::info!(path = %path_s, kind, "store commerce: original open queued, real feed");
                return 1;
            }
            tracing::info!(path = %path_s, kind, ret = r, "store commerce: original open failed, injecting catalog");
        } else {
            tracing::info!(path = %path_s, kind, "store commerce: no trampoline, injecting catalog");
        }
    } else {
        
        if orig == 0 {
            tracing::info!(path = %path_s, kind, "store commerce: open, no trampoline");
            return 0;
        }
        let f: CommerceOpen = unsafe { std::mem::transmute(orig) };
        let r = f(path_obj, path, arg3, arg4, arg5, arg6, path_obj2, arg8a, arg8b, arg9);
        tracing::info!(path = %path_s, kind, ret = r, "store commerce: open (passthrough)");
        return r;
    }
    
    let xml = catalog_xml();
    let alloc: TitleAlloc = unsafe { std::mem::transmute(base + 0x4F97130) };
    let size = xml.len() + 0x100;
    let data = alloc(size);
    if data == 0 {
        tracing::warn!(path = %path_s, size, "store commerce: catalog alloc failed");
        return 0;
    }
    
    
    
    
    
    
    
    
    
    
    
    
    unsafe {
        std::ptr::copy_nonoverlapping(xml.as_ptr(), data as *mut u8, xml.len());
        let buf = comm + 0x18;
        std::ptr::write_unaligned(buf as *mut u64, data as u64);
        std::ptr::write_unaligned((buf + 0x18) as *mut u32, size as u32);
        std::ptr::write_unaligned((buf + 0x1C) as *mut u32, xml.len() as u32);
        std::ptr::write_unaligned((comm + 0x10) as *mut u16, 0u16);
        std::ptr::write_unaligned((comm + 0x40) as *mut u32, 3u32);
        std::ptr::write_unaligned((comm + 0x50) as *mut u8, 0x15u8);
        let r = comm + 0x48;
        std::ptr::write_unaligned((r + 0x220) as *mut i32, -1i32);
        std::ptr::write_bytes((r + 0x228) as *mut u8, 0, 16);
        std::ptr::write_unaligned((r + 0x204) as *mut u32, 0);
        std::ptr::write_unaligned((r + 0x208) as *mut u8, 0);
    }
    tracing::info!(
        path = %path_s,
        kind,
        bytes = xml.len(),
        data = format_args!("{data:#x}"),
        "store commerce: open, catalog injected"
    );
    1
}











const STATECHECK_RVA: usize = 0x3EC2450;
const STATECHECK_ENTRY: &[u8] = &[
    0x0F, 0xB6, 0x81, 0xB0, 0x02, 0x00, 0x00, 
    0x83, 0xF8, 0x02, 
];


static ORIG_COMMERCE_STATE: AtomicUsize = AtomicUsize::new(0);

static LAST_COMM_STATE: AtomicU8 = AtomicU8::new(0xFF);

extern "system" fn hook_commerce_state(comm: usize) {
    let kind;
    let state_before;
    
    
    unsafe {
        kind = std::ptr::read_unaligned(comm as *const u32);
        state_before = std::ptr::read_unaligned((comm + 0x2B0) as *const u8);
        let last = LAST_COMM_STATE.load(Ordering::Acquire);
        if state_before != last {
            
            
            
            
            
            
            let flag = std::ptr::read_unaligned((comm + 0x2B1) as *const u8);
            let prod_count = std::ptr::read_unaligned((comm + 0x10) as *const u16);
            let remaining = std::ptr::read_unaligned((comm + 0x34) as *const u32);
            let parser_state = std::ptr::read_unaligned((comm + 0x50) as *const u8);
            let phase = std::ptr::read_unaligned((comm + 0x40) as *const u32);
            tracing::info!(
                kind,
                state_before,
                flag,
                prod_count,
                remaining,
                parser_state,
                phase,
                "store commerce: state"
            );
            LAST_COMM_STATE.store(state_before, Ordering::Release);
        }
    }
    let orig = ORIG_COMMERCE_STATE.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type StateCheck = extern "system" fn(usize);
    let f: StateCheck = unsafe { std::mem::transmute(orig) };
    
    f(comm);
    
    
    
    unsafe {
        let state_after = std::ptr::read_unaligned((comm + 0x2B0) as *const u8);
        if state_after != state_before {
            let flag = std::ptr::read_unaligned((comm + 0x2B1) as *const u8);
            let prod_count = std::ptr::read_unaligned((comm + 0x10) as *const u16);
            let remaining = std::ptr::read_unaligned((comm + 0x34) as *const u32);
            let parser_state = std::ptr::read_unaligned((comm + 0x50) as *const u8);
            tracing::info!(
                kind,
                state_before,
                state_after,
                flag,
                prod_count,
                remaining,
                parser_state,
                "store commerce: state machine result"
            );
        }
    }
}

























const LOAD_RVA: usize = 0x3EC2470;
const LOAD_ENTRY: &[u8] = &[
    0x56, 
    0x48, 0x83, 0xEC, 0x20, 
];


static ORIG_COMMERCE_LOAD: AtomicUsize = AtomicUsize::new(0);

static LOAD_BASE: AtomicUsize = AtomicUsize::new(0);

extern "system" fn hook_commerce_load(comm: usize) {
    let kind;
    let gate;
    let feat;
    
    
    unsafe {
        kind = std::ptr::read_unaligned(comm as *const u32);
        let base = LOAD_BASE.load(Ordering::Acquire);
        
        
        if base != 0 && kind < 4 {
            let rec = base + 0x9848C70 + (kind as usize) * 0x13D8;
            std::ptr::write_unaligned(rec as *mut u64, 0u64);
            std::ptr::write_unaligned((rec + 0x2A8) as *mut u32, 1u32);
            let f = std::ptr::read_unaligned((rec + 0x458) as *const u32);
            feat = f;
            std::ptr::write_unaligned((rec + 0x458) as *mut u32, (f | 0x20) & !0x80u32);
        } else {
            feat = 0;
        }
        
        
        gate = if base != 0 {
            type Gate = extern "system" fn(u32) -> u32;
            let g: Gate = std::mem::transmute(base + 0x51180F0);
            g(kind)
        } else {
            u32::MAX
        };
    }
    tracing::info!(kind, gate, feat = format_args!("{feat:#x}"), "store commerce: load entry");
    let orig = ORIG_COMMERCE_LOAD.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type LoadEntry = extern "system" fn(usize);
    let f: LoadEntry = unsafe { std::mem::transmute(orig) };
    
    f(comm);
    
    
    unsafe {
        let state = std::ptr::read_unaligned((comm + 0x2B0) as *const u8);
        tracing::info!(kind, state, "store commerce: load entry done");
    }
}










const TICK_RVA: usize = 0x3EC2FE0;
const TICK_ENTRY: &[u8] = &[
    0x56, 
    0x57, 
    0x48, 0x83, 0xEC, 0x28, 
];


static ORIG_STORE_TICK: AtomicUsize = AtomicUsize::new(0);

static LAST_TICK_FIELDS: AtomicU64 = AtomicU64::new(u64::MAX);

static TICK_GATE_FORCED: AtomicBool = AtomicBool::new(false);

extern "system" fn hook_store_tick(store: usize) {
    
    unsafe {
        let comm = store.wrapping_add(8);
        let phase = std::ptr::read_unaligned((store + 0x2E0) as *const u8);
        let done = std::ptr::read_unaligned((store + 0x2F8) as *const u8);
        let refresh = std::ptr::read_unaligned((store + 0x2F9) as *const u8);
        let gate = std::ptr::read_unaligned((store + 0x2B9) as *const u8);
        let cflag = std::ptr::read_unaligned((comm + 0x2B1) as *const u8);
        let count = std::ptr::read_unaligned((comm + 0x10) as *const u16);
        let packed = (phase as u64)
            | ((done as u64) << 8)
            | ((refresh as u64) << 16)
            | ((gate as u64) << 24)
            | ((cflag as u64) << 32)
            | ((count as u64) << 40);
        if packed != LAST_TICK_FIELDS.load(Ordering::Acquire) {
            tracing::info!(
                phase,
                done,
                refresh,
                gate,
                cflag,
                count,
                "store tick: fields"
            );
            LAST_TICK_FIELDS.store(packed, Ordering::Release);
        }
        
        
        
        if cflag & 2 != 0 && count > 0 && phase == 0 {
            std::ptr::write_unaligned((store + 0x2E0) as *mut u8, 1);
            tracing::info!("store tick: armed phase=1");
        }
        
        if gate & 2 == 0 && !TICK_GATE_FORCED.swap(true, Ordering::AcqRel) {
            std::ptr::write_unaligned((store + 0x2B9) as *mut u8, gate | 2);
            tracing::info!("store tick: gate bit1 forced");
        }
        
        
        let base = LOADER_CHAIN_BASE.load(Ordering::Acquire);
        if base != 0 {
            force_gta_widgets(base);
        }
    }
    let orig = ORIG_STORE_TICK.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type Tick = extern "system" fn(usize);
    let f: Tick = unsafe { std::mem::transmute(orig) };
    
    f(store);
}







const BUILDER_RVA: usize = 0x3EC31D0;
const BUILDER_ENTRY: &[u8] = &[
    0x41, 0x57, 
    0x41, 0x56, 
    0x41, 0x55, 
    0x41, 0x54, 
    0x56, 
    0x57, 
    0x55, 
    0x53, 
    0x48, 0x83, 0xEC, 0x48, 
];


static ORIG_TILE_BUILDER: AtomicUsize = AtomicUsize::new(0);

static BUILDER_BASE: AtomicUsize = AtomicUsize::new(0);

extern "system" fn hook_tile_builder(store: usize) {
    
    let (gate, count) = unsafe {
        (
            std::ptr::read_unaligned((store + 0x2B9) as *const u8),
            std::ptr::read_unaligned((store + 0x18) as *const u16),
        )
    };
    tracing::info!(gate, count, "store tiles: builder entered");
    let orig = ORIG_TILE_BUILDER.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type Builder = extern "system" fn(usize);
    let f: Builder = unsafe { std::mem::transmute(orig) };
    f(store);
    
    
    
    type GetItem = extern "system" fn(usize, u32) -> usize;
    type TypeOf = extern "system" fn(usize) -> i32;
    let base = BUILDER_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    
    
    unsafe {
        let comm = store.wrapping_add(8);
        let get: GetItem = std::mem::transmute(base.wrapping_add(0x3EC2940));
        for idx in 0..count {
            let item = get(comm, idx as u32);
            if item == 0 {
                continue;
            }
            let vtable = *(item as *const usize);
            let type_of: TypeOf = std::mem::transmute(*(vtable as *const usize).wrapping_add(3));
            let kind = type_of(item);
            let id = *(item.wrapping_add(8) as *const u32);
            if kind == 1 {
                let accepted = *(item.wrapping_add(0x98) as *const u16);
                tracing::info!(idx, kind, id = format_args!("{id:08X}"), accepted, "store tiles: category");
            } else {
                let refs = *(item.wrapping_add(0x80) as *const u16);
                let flag = *(item.wrapping_add(0x88) as *const u8);
                let bits = *(item.wrapping_add(0x118) as *const u8);
                let release = *(item.wrapping_add(0x110) as *const u64);
                tracing::info!(
                    idx,
                    kind,
                    id = format_args!("{id:08X}"),
                    refs,
                    flag,
                    bits,
                    release,
                    "store tiles: product"
                );
            }
        }
    }
}









































const COMP_RVA: usize = 0x7659998;

const COMP_STATE_OFF: usize = 0x44;

const COMP_FN_OFF: usize = 0x50;

const G28_OFF: usize = 0x90;

const G34_OFF: usize = 0x9C;

const G38_OFF: usize = 0xA0;

const G30_OFF: usize = 0x98;



const DSTATE_OFF: usize = 0x48;
const REQTS_OFF: usize = 0x78;
const DEBOUNCE_RVA: usize = 0xA9437AC;




const CREATOR_RVA: usize = 0x32BE1B0;
const CREATOR_ENTRY: &[u8] = &[
    0x56, 
    0x57, 
    0x48, 0x83, 0xEC, 0x28, 
];



const DRIVER_RVA: usize = 0x32BE440;
const DRIVER_ENTRY: &[u8] = &[
    0x56, 
    0x53, 
    0x48, 0x81, 0xEC, 0xB8, 0x04, 0x00, 0x00, 
];



const LOADFN_RVA: usize = 0x32BC560;
const LOADFN_ENTRY: &[u8] = &[
    0x41, 0x56, 
    0x56, 
    0x57, 
    0x53, 
    0x48, 0x83, 0xEC, 0x28, 
];




const FEED_RVA: usize = 0x32BC4A0;
const FEED_ENTRY: &[u8] = &[
    0x48, 0x83, 0xB9, 0x40, 0x08, 0x00, 0x00, 0x00, 
];



const WIDGET_RVA: usize = 0x3EC8790;
const WIDGET_ENTRY: &[u8] = &[
    0x41, 0x57, 
    0x41, 0x56, 
    0x56, 
    0x57, 
    0x53, 
    0x48, 0x81, 0xEC, 0xA0, 0x00, 0x00, 0x00, 
];





const POLL_RVA: usize = 0x32BE6A0;
const POLL_ENTRY: &[u8] = &[
    0x48, 0x83, 0xEC, 0x38, 
    0x48, 0x8B, 0x05, 0x6D, 0xB3, 0x39, 0x04, 
];

const POLL_RIP: &[usize] = &[7];





const DISP_RVA: usize = 0x32BE0F0;
const DISP_ENTRY: &[u8] = &[
    0x41, 0x56, 
    0x56, 
    0x57, 
    0x53, 
    0x48, 0x83, 0xEC, 0x28, 
];


static ORIG_LOADER_CREATOR: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOADER_DRIVER: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOADER_LOAD: AtomicUsize = AtomicUsize::new(0);
static ORIG_LOADER_FEED: AtomicUsize = AtomicUsize::new(0);
static ORIG_TILE_WIDGET: AtomicUsize = AtomicUsize::new(0);
static ORIG_COMPANION_POLL: AtomicUsize = AtomicUsize::new(0);
static ORIG_DISPATCHER: AtomicUsize = AtomicUsize::new(0);

static LOADER_CHAIN_BASE: AtomicUsize = AtomicUsize::new(0);

static LAST_DRIVER_SNAP: AtomicU64 = AtomicU64::new(u64::MAX);

static LAST_POLL_SNAP: AtomicU64 = AtomicU64::new(u64::MAX);

static LAST_DISP_SNAP: AtomicU64 = AtomicU64::new(u64::MAX);


unsafe fn comp_state(base: usize) -> u8 {
    if base == 0 {
        return 0xFF;
    }
    
    unsafe { std::ptr::read_unaligned((base + COMP_RVA + COMP_STATE_OFF) as *const u8) }
}



unsafe fn loader_ptr(base: usize) -> usize {
    if base == 0 {
        return 0;
    }
    
    unsafe { std::ptr::read_unaligned((base + COMP_RVA + G28_OFF) as *const usize) }
}



unsafe fn driver_state(base: usize) -> u8 {
    if base == 0 {
        return 0xFF;
    }
    
    unsafe { std::ptr::read_unaligned((base + COMP_RVA + G34_OFF) as *const u8) }
}



unsafe fn poll_state(base: usize) -> u8 {
    if base == 0 {
        return 0xFF;
    }
    
    unsafe { std::ptr::read_unaligned((base + COMP_RVA + G38_OFF) as *const u8) }
}



unsafe fn secondary_state(base: usize) -> u8 {
    if base == 0 {
        return 0xFF;
    }
    
    unsafe { std::ptr::read_unaligned((base + COMP_RVA + G30_OFF) as *const u8) }
}




extern "system" fn hook_loader_creator(_arg: usize) {
    let base = LOADER_CHAIN_BASE.load(Ordering::Acquire);
    
    let (state, fn_ptr) = unsafe {
        (
            comp_state(base),
            std::ptr::read_unaligned((base + COMP_RVA + COMP_FN_OFF) as *const usize),
        )
    };
    tracing::info!(state, fn_ptr = format_args!("{fn_ptr:#x}"), "tile loader: creator entered");
    let orig = ORIG_LOADER_CREATOR.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type Creator = extern "system" fn(usize);
    let f: Creator = unsafe { std::mem::transmute(orig) };
    
    f(_arg);
    
    unsafe {
        let loader = loader_ptr(base);
        tracing::info!(
            loader = format_args!("{loader:#x}"),
            g34 = driver_state(base),
            "tile loader: creator done"
        );
    }
}


extern "system" fn hook_loader_driver() {
    let base = LOADER_CHAIN_BASE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    
    unsafe {
        let g34 = driver_state(base);
        let g38 = poll_state(base);
        let g30 = secondary_state(base);
        let cstate = comp_state(base);
        let loader = loader_ptr(base);
        let (l830, l84c, record, kind) = if loader != 0 {
            (
                std::ptr::read_unaligned((loader + 0x830) as *const u32),
                std::ptr::read_unaligned((loader + 0x84C) as *const u32),
                std::ptr::read_unaligned((loader + 0x840) as *const usize),
                std::ptr::read_unaligned((loader + 0x848) as *const u32),
            )
        } else {
            (0, 0, 0, 0)
        };
        let rec_bit = (record != 0) as u64;
        let snap = (g34 as u64)
            | ((g38 as u64) << 8)
            | ((g30 as u64) << 16)
            | ((cstate as u64) << 24)
            | ((l830 as u64) << 32)
            | ((l84c as u64) << 40)
            | (rec_bit << 48)
            | ((kind as u64) << 49);
        if snap != LAST_DRIVER_SNAP.load(Ordering::Acquire) {
            
            
            
            let g18 = std::ptr::read_unaligned((base + COMP_RVA + 0x80) as *const usize);
            let provider = if g18 != 0 {
                std::ptr::read_unaligned((g18 + 0x18) as *const usize)
            } else {
                0
            };
            let vtable = if provider != 0 {
                std::ptr::read_unaligned(provider as *const usize)
            } else {
                0
            };
            let fnslot10 = std::ptr::read_unaligned((base + COMP_RVA + 0x10) as *const usize);
            let relts = std::ptr::read_unaligned((base + COMP_RVA + 0x30) as *const u64);
            let slotsel = std::ptr::read_unaligned((base + COMP_RVA + 0x34) as *const u8);
            let dstate = std::ptr::read_unaligned((base + COMP_RVA + DSTATE_OFF) as *const u32);
            let reqfn = std::ptr::read_unaligned((base + COMP_RVA + COMP_FN_OFF) as *const usize);
            let (path, mode) = if loader != 0 {
                let mode = std::ptr::read_unaligned((loader + 0x838) as *const u32);
                
                
                
                let mut path = String::new();
                for i in 0..0x800usize {
                    let c = std::ptr::read_unaligned((loader + 0x30 + i) as *const u8);
                    if c == 0 {
                        break;
                    }
                    path.push(c as char);
                }
                (path, mode)
            } else {
                (String::new(), 0)
            };
            tracing::info!(
                g34,
                g38,
                g30,
                cstate,
                l830,
                l84c,
                record = format_args!("{record:#x}"),
                kind,
                mode,
                path = %path,
                g18 = format_args!("{g18:#x}"),
                provider = format_args!("{provider:#x}"),
                vtable = format_args!("{vtable:#x}"),
                fnslot10 = format_args!("{fnslot10:#x}"),
                relts,
                slotsel,
                dstate,
                reqfn = format_args!("{reqfn:#x}"),
                "tile loader: driver"
            );
            LAST_DRIVER_SNAP.store(snap, Ordering::Release);
        }
    }
    let orig = ORIG_LOADER_DRIVER.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type Driver = extern "system" fn();
    let f: Driver = unsafe { std::mem::transmute(orig) };
    
    f();
}




extern "system" fn hook_loader_load(loader: usize) {
    
    unsafe {
        let record = std::ptr::read_unaligned((loader + 0x840) as *const usize);
        let kind = std::ptr::read_unaligned((loader + 0x848) as *const u32);
        let mode = std::ptr::read_unaligned((loader + 0x838) as *const u32);
        let state = std::ptr::read_unaligned((loader + 0x830) as *const u32);
        tracing::info!(
            record = format_args!("{record:#x}"),
            kind,
            mode,
            state,
            "tile loader: load"
        );
    }
    let orig = ORIG_LOADER_LOAD.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type LoadFn = extern "system" fn(usize);
    let f: LoadFn = unsafe { std::mem::transmute(orig) };
    
    f(loader);
    
    unsafe {
        let result = std::ptr::read_unaligned((loader + 0x834) as *const usize);
        let state = std::ptr::read_unaligned((loader + 0x830) as *const u32);
        tracing::info!(
            result = format_args!("{result:#x}"),
            state,
            "tile loader: load done"
        );
    }
}




extern "system" fn hook_loader_feed(loader: usize, buf: usize) -> usize {
    
    unsafe {
        let record = std::ptr::read_unaligned((loader + 0x840) as *const usize);
        let kind = std::ptr::read_unaligned((loader + 0x848) as *const u32);
        let state = std::ptr::read_unaligned((loader + 0x830) as *const u32);
        tracing::info!(
            record = format_args!("{record:#x}"),
            kind,
            state,
            buf = format_args!("{buf:#x}"),
            "tile loader: feed"
        );
    }
    let orig = ORIG_LOADER_FEED.load(Ordering::Acquire);
    if orig == 0 {
        return 0;
    }
    type Feed = extern "system" fn(usize, usize) -> usize;
    let f: Feed = unsafe { std::mem::transmute(orig) };
    
    let r = f(loader, buf);
    tracing::info!(ret = r, "tile loader: feed done");
    r
}




extern "system" fn hook_tile_widget(hash: u32, path: usize, record: usize, kind: u32) -> i32 {
    
    let path_s = if path != 0 {
        unsafe {
            let mut s = String::new();
            for i in 0..512 {
                let c = *(path.wrapping_add(i) as *const u8);
                if c == 0 {
                    break;
                }
                s.push(c as char);
            }
            s
        }
    } else {
        String::from("(null)")
    };
    tracing::info!(
        hash = format_args!("{hash:08X}"),
        path = %path_s,
        record = format_args!("{record:#x}"),
        kind,
        "tile loader: widget"
    );
    let orig = ORIG_TILE_WIDGET.load(Ordering::Acquire);
    if orig == 0 {
        return -1;
    }
    type Widget = extern "system" fn(u32, usize, usize, u32) -> i32;
    let f: Widget = unsafe { std::mem::transmute(orig) };
    
    let r = f(hash, path, record, kind);
    tracing::info!(ret = r, "tile loader: widget done");
    r
}




extern "system" fn hook_companion_poll(obj: usize) {
    let base = LOADER_CHAIN_BASE.load(Ordering::Acquire);
    
    unsafe {
        let g38 = poll_state(base);
        let g34 = driver_state(base);
        let snap = (g38 as u64) | ((g34 as u64) << 8) | ((obj != 0) as u64) << 16;
        if snap != LAST_POLL_SNAP.load(Ordering::Acquire) {
            tracing::info!(
                g38,
                g34,
                obj = format_args!("{obj:#x}"),
                "tile loader: poll"
            );
            LAST_POLL_SNAP.store(snap, Ordering::Release);
        }
    }
    let orig = ORIG_COMPANION_POLL.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type Poll = extern "system" fn(usize);
    let f: Poll = unsafe { std::mem::transmute(orig) };
    
    f(obj);
}







extern "system" fn hook_dispatcher(a1: usize, a2: usize, a3: usize) {
    let base = LOADER_CHAIN_BASE.load(Ordering::Acquire);
    
    unsafe {
        let dstate = std::ptr::read_unaligned((base + COMP_RVA + DSTATE_OFF) as *const u32);
        let cstate = comp_state(base);
        let gate = if a3 != 0 {
            std::ptr::read_unaligned(a3 as *const u8)
        } else {
            0xFF
        };
        let reqfn = std::ptr::read_unaligned((base + COMP_RVA + COMP_FN_OFF) as *const usize);
        let reqts = std::ptr::read_unaligned((base + COMP_RVA + REQTS_OFF) as *const u64);
        let time = std::ptr::read_unaligned((base + DEBOUNCE_RVA) as *const u32);
        let snap = (dstate as u64)
            | ((cstate as u64) << 32)
            | ((gate as u64) << 40)
            | ((reqfn != 0) as u64) << 48
            | ((reqts != 0) as u64) << 49;
        if snap != LAST_DISP_SNAP.load(Ordering::Acquire) {
            tracing::info!(
                dstate,
                cstate,
                gate,
                reqfn = format_args!("{reqfn:#x}"),
                reqts,
                time,
                a1 = format_args!("{a1:#x}"),
                a2 = format_args!("{a2:#x}"),
                "tile loader: dispatcher"
            );
            LAST_DISP_SNAP.store(snap, Ordering::Release);
        }
    }
    let orig = ORIG_DISPATCHER.load(Ordering::Acquire);
    if orig == 0 {
        return;
    }
    type Disp = extern "system" fn(usize, usize, usize);
    let f: Disp = unsafe { std::mem::transmute(orig) };
    
    f(a1, a2, a3);
}










































const GTA_GATE_RVA: usize = 0x40EC200;
const GTA_GATE_ENTRY: &[u8] = &[
    0x56, 
    0x48, 0x81, 0xEC, 0x90, 0x01, 0x00, 0x00, 
];





const GTA_OWN_RVA: usize = 0x3DDADB0;
const GTA_OWN_ENTRY: &[u8] = &[
    0x56, 
    0x57, 
    0x53, 
    0x48, 0x83, 0xEC, 0x20, 
];





const KV_SET_RVA: usize = 0x56BE3E0;
const KV_SET_ENTRY: &[u8] = &[
    0x56, 
    0x57, 
    0x53, 
    0x48, 0x83, 0xEC, 0x20, 
];


static ORIG_GTA_GATE: AtomicUsize = AtomicUsize::new(0);

static ORIG_GTA_OWN: AtomicUsize = AtomicUsize::new(0);

static ORIG_KV_SET: AtomicUsize = AtomicUsize::new(0);


const GTA_CACHE_KEY: u32 = 0x4B1;




extern "system" fn hook_gta_gate() -> i32 {
    let orig = ORIG_GTA_GATE.load(Ordering::Acquire);
    if orig == 0 {
        return 1;
    }
    type Gate = extern "system" fn() -> i32;
    let f: Gate = unsafe { std::mem::transmute(orig) };
    let r = f();
    if r == 0 {
        tracing::info!("gta+ gate: ownership answer 0 forced to 1");
        return 1;
    }
    r
}




extern "system" fn hook_gta_owned(store: usize, pid: usize) -> i32 {
    let orig = ORIG_GTA_OWN.load(Ordering::Acquire);
    if orig == 0 {
        return 1;
    }
    type Own = extern "system" fn(usize, usize) -> i32;
    let f: Own = unsafe { std::mem::transmute(orig) };
    let r = f(store, pid);
    if r == 0 {
        tracing::info!("gta+ ownership vcall: answer 0 forced to 1");
        return 1;
    }
    r
}




extern "system" fn hook_kv_set(acct: usize, key: u32, value: u32) -> i32 {
    let mut value = value;
    if key == GTA_CACHE_KEY && value != 1 {
        tracing::info!("gta+ cache: key 0x4B1 write {} forced to 1", value);
        value = 1;
    }
    let orig = ORIG_KV_SET.load(Ordering::Acquire);
    if orig == 0 {
        return 0;
    }
    type Set = extern "system" fn(usize, u32, u32) -> i32;
    let f: Set = unsafe { std::mem::transmute(orig) };
    f(acct, key, value)
}



const WIDGET_ARRAY: usize = 0x09890FA0;
const WIDGET_STRIDE: usize = 0x88;
const WIDGET_SLOTS: usize = 4;
const WIDGET_DEFAULT_RECORD: usize = 0x09890F08;


static WIDGET_FORCED: AtomicBool = AtomicBool::new(false);











unsafe fn force_gta_widgets(base: usize) {
    
    unsafe {
        let array = base.wrapping_add(WIDGET_ARRAY);
        for i in 0..WIDGET_SLOTS {
            let w = array.wrapping_add(i * WIDGET_STRIDE);
            std::ptr::write_unaligned(w.wrapping_add(0x10) as *mut u8, 1u8);
            std::ptr::write_unaligned(w.wrapping_add(0x28) as *mut u8, 1u8);
            std::ptr::write_unaligned(w.wrapping_add(0x30) as *mut u32, 2u32);
        }
        let rec = base.wrapping_add(WIDGET_DEFAULT_RECORD);
        std::ptr::write_unaligned(rec as *mut u8, 1u8);
        std::ptr::write_unaligned(rec.wrapping_add(0x10) as *mut u32, 1u32);
    }
    if !WIDGET_FORCED.swap(true, Ordering::AcqRel) {
        tracing::info!("gta+ widgets: array 0x09890FA0 forced (4 slots active/enabled/clickable)");
    }
}

pub fn install(hash: &str, base: usize) {
    if !hash.eq_ignore_ascii_case(BUILD) {
        return;
    }
    let mode = std::env::var("LARP_STORE").unwrap_or_default();
    if !matches!(mode.trim(), "offline" | "online") {
        return;
    }
    let mut patched = 0usize;
    for p in [
        CODE_PRODUCER,
        STORE_LOOP_DEFAULT,
        ALERT_INSERT,
        FLAG_FORCE_DISPLAY,
        BUILDER_FLAG_GATE,
    ] {
        
        match unsafe { larp_loader::patch(base + p.rva, p.expect, p.write) } {
            Ok(()) => patched += 1,
            Err(e) => tracing::warn!(
                patch = p.name,
                rva = format_args!("{:#x}", p.rva),
                "store patch skipped: {e}"
            ),
        }
    }
    if patched > 0 {
        println!("store          patched {patched} title site(s)");
    }
    
    
    match unsafe {
        larp_loader::detour(
            base + SETTER_RVA,
            SETTER_ENTRY,
            &[],
            hook_set_image_path as *const () as usize,
            &ORIG_SET_IMAGE_PATH,
        )
    } {
        Ok(()) => println!("store          image path log detour placed"),
        Err(e) => tracing::warn!("store image path log detour failed: {e}"),
    }
    
    
    SCHEDULER_BASE.store(base, Ordering::Release);
    match unsafe {
        larp_loader::detour(
            base + SCHEDULER_RVA,
            SCHEDULER_ENTRY,
            &[],
            hook_image_scheduler as *const () as usize,
            &ORIG_IMAGE_SCHEDULER,
        )
    } {
        Ok(()) => println!("store          image scheduler log detour placed"),
        Err(e) => tracing::warn!("store image scheduler log detour failed: {e}"),
    }
    
    
    
    OPEN_BASE.store(base, Ordering::Release);
    match unsafe {
        larp_loader::detour(
            base + COMMERCE_RVA,
            COMMERCE_ENTRY,
            &[],
            hook_commerce_open as *const () as usize,
            &ORIG_COMMERCE_OPEN,
        )
    } {
        Ok(()) => println!("store          commerce open detour placed"),
        Err(e) => tracing::warn!("store commerce open detour failed: {e}"),
    }
    
    
    match unsafe {
        larp_loader::detour(
            base + STATECHECK_RVA,
            STATECHECK_ENTRY,
            &[],
            hook_commerce_state as *const () as usize,
            &ORIG_COMMERCE_STATE,
        )
    } {
        Ok(()) => println!("store          commerce state log detour placed"),
        Err(e) => tracing::warn!("store commerce state log detour failed: {e}"),
    }
    
    
    
    LOAD_BASE.store(base, Ordering::Release);
    match unsafe {
        larp_loader::detour(
            base + LOAD_RVA,
            LOAD_ENTRY,
            &[],
            hook_commerce_load as *const () as usize,
            &ORIG_COMMERCE_LOAD,
        )
    } {
        Ok(()) => println!("store          commerce load log detour placed"),
        Err(e) => tracing::warn!("store commerce load log detour failed: {e}"),
    }
    
    
    match unsafe {
        larp_loader::detour(
            base + TICK_RVA,
            TICK_ENTRY,
            &[],
            hook_store_tick as *const () as usize,
            &ORIG_STORE_TICK,
        )
    } {
        Ok(()) => println!("store          store tick log detour placed"),
        Err(e) => tracing::warn!("store store tick log detour failed: {e}"),
    }
    
    BUILDER_BASE.store(base, Ordering::Release);
    match unsafe {
        larp_loader::detour(
            base + BUILDER_RVA,
            BUILDER_ENTRY,
            &[],
            hook_tile_builder as *const () as usize,
            &ORIG_TILE_BUILDER,
        )
    } {
        Ok(()) => println!("store          tile builder log detour placed"),
        Err(e) => tracing::warn!("store tile builder log detour failed: {e}"),
    }
    
    
    
    LOADER_CHAIN_BASE.store(base, Ordering::Release);
    for (name, rva, entry, rip, hook, orig) in [
        (
            "loader creator",
            CREATOR_RVA,
            CREATOR_ENTRY,
            [].as_slice(),
            hook_loader_creator as *const () as usize,
            &ORIG_LOADER_CREATOR,
        ),
        (
            "loader driver",
            DRIVER_RVA,
            DRIVER_ENTRY,
            [].as_slice(),
            hook_loader_driver as *const () as usize,
            &ORIG_LOADER_DRIVER,
        ),
        (
            "loader load",
            LOADFN_RVA,
            LOADFN_ENTRY,
            [].as_slice(),
            hook_loader_load as *const () as usize,
            &ORIG_LOADER_LOAD,
        ),
        (
            "loader feed",
            FEED_RVA,
            FEED_ENTRY,
            [].as_slice(),
            hook_loader_feed as *const () as usize,
            &ORIG_LOADER_FEED,
        ),
        (
            "tile widget",
            WIDGET_RVA,
            WIDGET_ENTRY,
            [].as_slice(),
            hook_tile_widget as *const () as usize,
            &ORIG_TILE_WIDGET,
        ),
        (
            "companion poll",
            POLL_RVA,
            POLL_ENTRY,
            POLL_RIP,
            hook_companion_poll as *const () as usize,
            &ORIG_COMPANION_POLL,
        ),
        (
            "loader dispatcher",
            DISP_RVA,
            DISP_ENTRY,
            [].as_slice(),
            hook_dispatcher as *const () as usize,
            &ORIG_DISPATCHER,
        ),
    ] {
        match unsafe { larp_loader::detour(base + rva, entry, rip, hook, orig) } {
            Ok(()) => println!("store          {name} log detour placed"),
            Err(e) => tracing::warn!("store {name} log detour failed: {e}"),
        }
    }
    
    
    
    for (name, rva, entry, hook, orig) in [
        (
            "gta+ gate",
            GTA_GATE_RVA,
            GTA_GATE_ENTRY,
            hook_gta_gate as *const () as usize,
            &ORIG_GTA_GATE,
        ),
        (
            "gta+ ownership",
            GTA_OWN_RVA,
            GTA_OWN_ENTRY,
            hook_gta_owned as *const () as usize,
            &ORIG_GTA_OWN,
        ),
        (
            "gta+ cache",
            KV_SET_RVA,
            KV_SET_ENTRY,
            hook_kv_set as *const () as usize,
            &ORIG_KV_SET,
        ),
    ] {
        match unsafe { larp_loader::detour(base + rva, entry, &[], hook, orig) } {
            Ok(()) => println!("store          {name} detour placed"),
            Err(e) => tracing::warn!("store {name} detour failed: {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_lengths_match() {
        assert_eq!(CODE_PRODUCER.expect.len(), CODE_PRODUCER.write.len());
        assert_eq!(STORE_LOOP_DEFAULT.expect.len(), STORE_LOOP_DEFAULT.write.len());
        assert_eq!(ALERT_INSERT.expect.len(), ALERT_INSERT.write.len());
        assert_eq!(FLAG_FORCE_DISPLAY.expect.len(), FLAG_FORCE_DISPLAY.write.len());
        assert_eq!(BUILDER_FLAG_GATE.expect.len(), BUILDER_FLAG_GATE.write.len());
    }

    #[test]
    fn setter_entry_is_detour_sized() {
        
        assert!((5..=19).contains(&SETTER_ENTRY.len()));
        assert_eq!(SETTER_ENTRY.len(), 14);
    }

    #[test]
    fn scheduler_entry_is_detour_sized() {
        
        
        assert!((5..=19).contains(&SCHEDULER_ENTRY.len()));
        assert_eq!(SCHEDULER_ENTRY.len(), 16);
    }

    #[test]
    fn commerce_entry_is_detour_sized() {
        
        
        assert!((5..=19).contains(&COMMERCE_ENTRY.len()));
        assert_eq!(COMMERCE_ENTRY.len(), 17);
    }

    #[test]
    fn statecheck_entry_is_detour_sized() {
        
        
        
        assert!((5..=19).contains(&STATECHECK_ENTRY.len()));
        assert_eq!(STATECHECK_ENTRY.len(), 10);
    }

    #[test]
    fn load_entry_is_detour_sized() {
        
        assert!((5..=19).contains(&LOAD_ENTRY.len()));
        assert_eq!(LOAD_ENTRY.len(), 5);
    }

    #[test]
    fn loader_chain_entries_are_detour_sized() {
        
        assert!((5..=19).contains(&CREATOR_ENTRY.len()));
        assert_eq!(CREATOR_ENTRY.len(), 6);
        
        assert!((5..=19).contains(&DRIVER_ENTRY.len()));
        assert_eq!(DRIVER_ENTRY.len(), 9);
        
        assert!((5..=19).contains(&LOADFN_ENTRY.len()));
        assert_eq!(LOADFN_ENTRY.len(), 9);
        
        assert!((5..=19).contains(&FEED_ENTRY.len()));
        assert_eq!(FEED_ENTRY.len(), 8);
        
        assert!((5..=19).contains(&WIDGET_ENTRY.len()));
        assert_eq!(WIDGET_ENTRY.len(), 14);
        
        assert!((5..=19).contains(&POLL_ENTRY.len()));
        assert_eq!(POLL_ENTRY.len(), 11);
        
        assert!(POLL_RIP.iter().all(|&at| at + 4 <= POLL_ENTRY.len()));
        
        
        assert!((5..=19).contains(&DISP_ENTRY.len()));
        assert_eq!(DISP_ENTRY.len(), 9);
    }

    #[test]
    fn gta_entries_are_detour_sized() {
        
        
        assert!((5..=19).contains(&GTA_GATE_ENTRY.len()));
        assert_eq!(GTA_GATE_ENTRY.len(), 8);
        
        assert!((5..=19).contains(&GTA_OWN_ENTRY.len()));
        assert_eq!(GTA_OWN_ENTRY.len(), 7);
        
        
        assert!((5..=19).contains(&KV_SET_ENTRY.len()));
        assert_eq!(KV_SET_ENTRY.len(), 7);
        
        assert_eq!(WIDGET_ARRAY, 0x09890FA0);
        assert_eq!(WIDGET_STRIDE, 0x88);
        assert_eq!(WIDGET_SLOTS, 4);
        assert_eq!(WIDGET_DEFAULT_RECORD, 0x09890F08);
        assert_eq!(GTA_CACHE_KEY, 0x4B1);
    }

    #[test]
    fn build_gate() {
        assert!(BUILD.eq_ignore_ascii_case("B99F876B74D4A77F03AF5F878223B27BD647B5C35A79D5DECD9F716504239E93"));
        assert!(!BUILD.eq_ignore_ascii_case(&BUILD[..8]));
    }

    #[test]
    fn catalog_xml_accepts_only_the_matching_generation() {
        let catalog = serde_json::json!({"products":[
            {"store_id":"9PN4LLBR8RCH","title":"A & B"}
        ]});
        let dir = std::env::temp_dir().join(format!("vodka-feed-{}-{}", std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join(commerce::FILE);
        let expected = commerce::build(&catalog);
        assert_eq!(offline_feed(&dir, &catalog), (expected.clone(), false));
        std::fs::write(&path, &expected).unwrap();
        assert_eq!(offline_feed(&dir, &catalog), (expected.clone(), true));
        std::fs::write(&path, [&expected[..], b"extra"].concat()).unwrap();
        assert_eq!(offline_feed(&dir, &catalog), (expected.clone(), false));
        std::fs::write(&path, commerce::EMPTY).unwrap();
        assert_eq!(offline_feed(&dir, &catalog), (expected, false));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }
}
