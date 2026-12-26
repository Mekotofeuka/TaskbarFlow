#![allow(non_snake_case, clippy::missing_safety_doc)]

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

const DLL_PROCESS_ATTACH: u32 = 1;
const WCA_ACCENT_POLICY: u32 = 19;
const PAGE_READWRITE: u32 = 0x04;
const FILE_MAP_READ_WRITE: u32 = 0x0006;
const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 0x0001;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x0002;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0004;

pub const POLICY_MAGIC: u32 = 0x5446_5032; // "TFP2"
pub const POLICY_VERSION: u32 = 2;
pub const MAX_TASKBAR_POLICIES: usize = 16;
const HEARTBEAT_TIMEOUT_MS: u64 = 4_000;

const THUMB_MAGIC: u32 = 0x5446_5431; // "TFT1"
const THUMB_VERSION: u32 = 1;
const THUMB_SYNC_MAGIC: usize = 0x5446_5448; // "TFTH"
const THUMB_HEARTBEAT_TIMEOUT_MS: u64 = 5_000;

const WM_NULL: u32 = 0x0000;
const WM_SHOWWINDOW: u32 = 0x0018;
const WM_WINDOWPOSCHANGING: u32 = 0x0046;
const GWL_EXSTYLE: i32 = -20;
const WS_EX_TRANSPARENT: isize = 0x0000_0020;
const DWMWA_CLOAK: u32 = 13;
const DWMWA_CLOAKED: u32 = 14;

const HOOK_STATE_ACTIVE: u32 = 1;
const HOOK_STATE_CONFLICT: u32 = 2;

#[repr(C)]
struct CwpStruct {
    lparam: isize,
    wparam: usize,
    message: u32,
    hwnd: isize,
}

#[repr(C)]
struct SharedThumbControl {
    magic: u32,
    version: u32,
    cloak_enabled: AtomicU32,
    _pad: u32,
    heartbeat_tick: AtomicU64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attribute: u32,
    data: *mut c_void,
    size_of_data: usize,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PolicyEntry {
    hwnd: u64,
    active: u32,
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
    _pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct PolicySlot {
    count: u32,
    _pad: u32,
    entries: [PolicyEntry; MAX_TASKBAR_POLICIES],
}

#[repr(C)]
struct SharedPolicyTable {
    magic: u32,
    version: u32,
    table_size: u32,
    enabled: AtomicU32,
    daemon_pid: AtomicU32,
    active_idx: AtomicU32,
    heartbeat_tick: AtomicU64,
    hook_state: AtomicU32,
    hook_explorer_pid: AtomicU32,
    override_count: AtomicU64,
    slots: [PolicySlot; 2],
}

type NtUserSetWcaFn = unsafe extern "system" fn(isize, *mut WindowCompositionAttribData) -> i32;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcessId() -> u32;
    fn GetModuleFileNameW(h_module: *mut c_void, buf: *mut u16, size: u32) -> u32;
    fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
    fn GetModuleHandleExW(flags: u32, module_name: *const u16, ph_module: *mut *mut c_void) -> i32;
    fn GetProcAddress(h_module: *mut c_void, proc_name: *const u8) -> *mut c_void;
    fn VirtualProtect(addr: *mut c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> i32;
    fn OpenFileMappingW(desired_access: u32, inherit: i32, name: *const u16) -> *mut c_void;
    fn MapViewOfFile(mapping: *mut c_void, access: u32, off_hi: u32, off_lo: u32, bytes: usize) -> *mut c_void;
    fn UnmapViewOfFile(base: *const c_void) -> i32;
    fn CloseHandle(h: *mut c_void) -> i32;
    fn GetTickCount64() -> u64;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn CallNextHookEx(hhk: *mut c_void, code: i32, wparam: usize, lparam: isize) -> isize;
    fn GetClassNameW(hwnd: isize, buf: *mut u16, max_count: i32) -> i32;
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, new_long: isize) -> isize;
}

#[link(name = "dwmapi")]
unsafe extern "system" {
    fn DwmGetWindowAttribute(hwnd: isize, attr: u32, pv_attr: *mut c_void, cb_attr: u32) -> i32;
    fn DwmSetWindowAttribute(hwnd: isize, attr: u32, pv_attr: *const c_void, cb_attr: u32) -> i32;
}

static HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
static HOOK_CONFLICT: AtomicBool = AtomicBool::new(false);
static ORIG_NT_WCA: AtomicUsize = AtomicUsize::new(0);
static MAP_HANDLE: AtomicUsize = AtomicUsize::new(0);
static MAP_VIEW: AtomicUsize = AtomicUsize::new(0);
static THUMB_MAP_HANDLE: AtomicUsize = AtomicUsize::new(0);
static THUMB_MAP_VIEW: AtomicUsize = AtomicUsize::new(0);
static IN_THUMB_SYNC: AtomicBool = AtomicBool::new(false);

// UTF-16 NUL-terminated constants.
const USER32_W: &[u16] = &[
    b'u' as u16, b's' as u16, b'e' as u16, b'r' as u16, b'3' as u16, b'2' as u16,
    b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
];
const WIN32U_W: &[u16] = &[
    b'w' as u16, b'i' as u16, b'n' as u16, b'3' as u16, b'2' as u16, b'u' as u16,
    b'.' as u16, b'd' as u16, b'l' as u16, b'l' as u16, 0,
];
const MAPPING_NAME_W: &[u16] = &[
    b'L' as u16, b'o' as u16, b'c' as u16, b'a' as u16, b'l' as u16, b'\\' as u16,
    b'T' as u16, b'a' as u16, b's' as u16, b'k' as u16, b'b' as u16, b'a' as u16,
    b'r' as u16, b'F' as u16, b'l' as u16, b'o' as u16, b'w' as u16, b'_' as u16,
    b'P' as u16, b'o' as u16, b'l' as u16, b'i' as u16, b'c' as u16, b'y' as u16,
    b'_' as u16, b'v' as u16, b'2' as u16, 0,
];
const THUMB_MAPPING_NAME_W: &[u16] = &[
    b'L' as u16, b'o' as u16, b'c' as u16, b'a' as u16, b'l' as u16, b'\\' as u16,
    b'T' as u16, b'a' as u16, b's' as u16, b'k' as u16, b'b' as u16, b'a' as u16,
    b'r' as u16, b'F' as u16, b'l' as u16, b'o' as u16, b'w' as u16, b'_' as u16,
    b'T' as u16, b'h' as u16, b'u' as u16, b'm' as u16, b'b' as u16, b'_' as u16,
    b'v' as u16, b'1' as u16, 0,
];
const THUMB_CLASS_W: &[u16] = &[
    b'T' as u16, b'a' as u16, b's' as u16, b'k' as u16, b'L' as u16, b'i' as u16,
    b's' as u16, b't' as u16, b'T' as u16, b'h' as u16, b'u' as u16, b'm' as u16,
    b'b' as u16, b'n' as u16, b'a' as u16, b'i' as u16, b'l' as u16, b'W' as u16,
    b'n' as u16, b'd' as u16,
];
const HOOK_DLL_SUBSTR: &[u16] = &[
    b't' as u16, b'a' as u16, b's' as u16, b'k' as u16, b'b' as u16, b'a' as u16,
    b'r' as u16, b'f' as u16, b'l' as u16, b'o' as u16, b'w' as u16, b'h' as u16,
    b'o' as u16, b'o' as u16, b'k' as u16,
];
const EXPLORER_SUFFIX: &[u16] = &[
    b'\\' as u16, b'e' as u16, b'x' as u16, b'p' as u16, b'l' as u16, b'o' as u16,
    b'r' as u16, b'e' as u16, b'r' as u16, b'.' as u16, b'e' as u16, b'x' as u16,
    b'e' as u16,
];

/// WH_CALLWNDPROC entry point on Explorer's taskbar thread:
/// 1) publishes hook health once shared memory is visible;
/// 2) synchronously applies in-process DWMWA_CLOAK on `TaskListThumbnailWnd` (zero flicker).
#[unsafe(no_mangle)]
pub unsafe extern "system" fn CallWndProcHook(code: i32, wparam: usize, lparam: isize) -> isize {
    if let Some(table_ptr) = unsafe { get_shared_table() } {
        unsafe { report_hook_status(table_ptr) };
    }
    if code >= 0 && lparam != 0 {
        let cwp = unsafe { &*(lparam as *const CwpStruct) };
        let interesting = cwp.message == WM_SHOWWINDOW
            || cwp.message == WM_WINDOWPOSCHANGING
            || (cwp.message == WM_NULL && cwp.wparam == THUMB_SYNC_MAGIC);
        if interesting && cwp.hwnd != 0 && unsafe { is_thumbnail_wnd(cwp.hwnd) } {
            unsafe { sync_thumbnail_cloak(cwp.hwnd) };
        }
    }
    unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
}

/// Note: With static CRT (`+crt-static`), we intentionally omit `DisableThreadLibraryCalls`
/// and pin the DLL upon successful IAT patch so `explorer.exe` can never crash on unload.
#[unsafe(no_mangle)]
pub unsafe extern "system" fn DllMain(
    _h_inst: *mut c_void,
    reason: u32,
    _reserved: *mut c_void,
) -> i32 {
    if reason == DLL_PROCESS_ATTACH && unsafe { is_explorer_process() } {
        unsafe { install_hook() };
    }
    1
}

unsafe fn is_explorer_process() -> bool {
    let mut buf = [0u16; 320];
    let len = unsafe { GetModuleFileNameW(ptr::null_mut(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len < EXPLORER_SUFFIX.len() || len >= buf.len() {
        return false;
    }
    let start = len - EXPLORER_SUFFIX.len();
    let Some(tail) = buf.get(start..len) else {
        return false;
    };
    for (&a, &b) in tail.iter().zip(EXPLORER_SUFFIX.iter()) {
        let al = if (b'A' as u16..=b'Z' as u16).contains(&a) { a + 32 } else { a };
        if al != b {
            return false;
        }
    }
    true
}

unsafe fn pin_self() -> bool {
    let mut hmod: *mut c_void = ptr::null_mut();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_PIN | GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            hooked_nt_wca as *const () as *const u16,
            &mut hmod,
        ) != 0
    }
}

/// Locates the 8-byte IAT pointer in user32.dll jumped to by `user32!SetWindowCompositionAttribute`
/// (`48 FF 25 <rel32>` -> `win32u!NtUserSetWindowCompositionAttribute`), pins this DLL in memory,
/// and atomically swaps the slot. Never unpatches so concurrent callers cannot hit unmapped code.
unsafe fn install_hook() {
    if HOOK_INSTALLED.load(Ordering::Acquire) {
        return;
    }
    unsafe {
        let user32 = GetModuleHandleW(USER32_W.as_ptr());
        let win32u = GetModuleHandleW(WIN32U_W.as_ptr());
        if user32.is_null() || win32u.is_null() {
            return;
        }
        let set_wca = GetProcAddress(user32, c"SetWindowCompositionAttribute".as_ptr().cast()) as *const u8;
        let nt_wca = GetProcAddress(win32u, c"NtUserSetWindowCompositionAttribute".as_ptr().cast()) as usize;
        if set_wca.is_null() || nt_wca == 0 {
            return;
        }

        // Scan first 24 bytes of SetWindowCompositionAttribute for `48 FF 25 <rel32>`.
        let mut slot_ptr: *mut usize = ptr::null_mut();
        let mut current_target: usize = 0;
        for off in 0..=17usize {
            if *set_wca.add(off) == 0x48
                && *set_wca.add(off + 1) == 0xFF
                && *set_wca.add(off + 2) == 0x25
            {
                let disp = ptr::read_unaligned(set_wca.add(off + 3) as *const i32) as isize;
                let next_rip = (set_wca as usize).wrapping_add(off + 7) as isize;
                let candidate = next_rip.wrapping_add(disp) as *mut usize;
                let val = *candidate;
                if val == nt_wca {
                    slot_ptr = candidate;
                    current_target = val;
                    break;
                } else if val != 0 && slot_ptr.is_null() {
                    // Remember first indirect jmp target to report conflict if third-party patched it.
                    current_target = val;
                }
            }
        }
        if slot_ptr.is_null() {
            if current_target != 0 && current_target != hooked_nt_wca as *const () as usize {
                // An earlier pinned TaskbarFlowHook DLL in explorer.exe already owns the WCA IAT slot.
                if is_own_hook_module(current_target) {
                    HOOK_INSTALLED.store(true, Ordering::Release);
                    HOOK_CONFLICT.store(false, Ordering::Release);
                } else {
                    HOOK_CONFLICT.store(true, Ordering::Release);
                }
            }
            return;
        }

        // Pin this DLL permanently in explorer.exe BEFORE patching the IAT slot.
        if !pin_self() {
            return;
        }

        let mut old_prot: u32 = 0;
        if VirtualProtect(slot_ptr.cast(), core::mem::size_of::<usize>(), PAGE_READWRITE, &mut old_prot) == 0 {
            return;
        }

        ORIG_NT_WCA.store(nt_wca, Ordering::Release);
        let slot_atomic = &*(slot_ptr as *const AtomicUsize);
        let my_fn = hooked_nt_wca as *const () as usize;
        if slot_atomic
            .compare_exchange(nt_wca, my_fn, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            HOOK_INSTALLED.store(true, Ordering::Release);
            HOOK_CONFLICT.store(false, Ordering::Release);
        } else {
            HOOK_CONFLICT.store(true, Ordering::Release);
        }

        let mut tmp: u32 = 0;
        let _ = VirtualProtect(slot_ptr.cast(), core::mem::size_of::<usize>(), old_prot, &mut tmp);
    }
}

unsafe fn report_hook_status(table_ptr: *mut SharedPolicyTable) {
    let table = unsafe { &*table_ptr };
    if table.magic != POLICY_MAGIC
        || table.version != POLICY_VERSION
        || table.table_size != core::mem::size_of::<SharedPolicyTable>() as u32
    {
        return;
    }
    let state = if HOOK_INSTALLED.load(Ordering::Acquire) {
        HOOK_STATE_ACTIVE
    } else if HOOK_CONFLICT.load(Ordering::Acquire) {
        HOOK_STATE_CONFLICT
    } else {
        return;
    };
    table.hook_state.store(state, Ordering::Release);
    table
        .hook_explorer_pid
        .store(unsafe { GetCurrentProcessId() }, Ordering::Release);
}

unsafe fn get_shared_table() -> Option<*mut SharedPolicyTable> {
    let existing = MAP_VIEW.load(Ordering::Acquire);
    if existing != 0 {
        return Some(existing as *mut SharedPolicyTable);
    }
    unsafe {
        let h = OpenFileMappingW(FILE_MAP_READ_WRITE, 0, MAPPING_NAME_W.as_ptr());
        if h.is_null() {
            return None;
        }
        let view = MapViewOfFile(
            h,
            FILE_MAP_READ_WRITE,
            0,
            0,
            core::mem::size_of::<SharedPolicyTable>(),
        );
        if view.is_null() {
            CloseHandle(h);
            return None;
        }
        let table = &*(view as *const SharedPolicyTable);
        if table.magic != POLICY_MAGIC
            || table.version != POLICY_VERSION
            || table.table_size != core::mem::size_of::<SharedPolicyTable>() as u32
        {
            UnmapViewOfFile(view);
            CloseHandle(h);
            return None;
        }
        if MAP_VIEW
            .compare_exchange(0, view as usize, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            MAP_HANDLE.store(h as usize, Ordering::Release);
            Some(view as *mut SharedPolicyTable)
        } else {
            UnmapViewOfFile(view);
            CloseHandle(h);
            let cur = MAP_VIEW.load(Ordering::Acquire);
            if cur != 0 { Some(cur as *mut SharedPolicyTable) } else { None }
        }
    }
}

/// Lock-free, zero-syscall, zero-panic double-buffered policy lookup.
unsafe fn lookup_policy(hwnd: u64) -> Option<AccentPolicy> {
    let table_ptr = unsafe { get_shared_table() }?;
    let table = unsafe { &*table_ptr };
    if table.magic != POLICY_MAGIC
        || table.version != POLICY_VERSION
        || table.table_size != core::mem::size_of::<SharedPolicyTable>() as u32
    {
        return None;
    }

    if table.enabled.load(Ordering::Acquire) == 0 {
        return None;
    }

    // Zero-syscall liveness check against daemon heartbeat (GetTickCount64 reads KUSER_SHARED_DATA).
    let hb = table.heartbeat_tick.load(Ordering::Acquire);
    let now = unsafe { GetTickCount64() };
    if hb == 0 || now.wrapping_sub(hb) > HEARTBEAT_TIMEOUT_MS {
        return None;
    }

    let idx = (table.active_idx.load(Ordering::Acquire) & 1) as usize;
    let slot = table.slots.get(idx)?;
    let count = (unsafe { ptr::read_volatile(&slot.count) } as usize).min(MAX_TASKBAR_POLICIES);

    for i in 0..count {
        let Some(entry_ref) = slot.entries.get(i) else {
            break;
        };
        let e = unsafe { ptr::read_volatile(entry_ref) };
        if e.hwnd == hwnd {
            if e.active != 0 {
                table.override_count.fetch_add(1, Ordering::Relaxed);
                return Some(AccentPolicy {
                    accent_state: e.accent_state,
                    accent_flags: e.accent_flags,
                    gradient_color: e.gradient_color,
                    animation_id: e.animation_id,
                });
            }
            return None;
        }
    }
    None
}

unsafe extern "system" fn hooked_nt_wca(
    hwnd: isize,
    data: *mut WindowCompositionAttribData,
) -> i32 {
    let orig_addr = ORIG_NT_WCA.load(Ordering::Acquire);
    if orig_addr == 0 {
        return 0;
    }
    let orig: NtUserSetWcaFn = unsafe { core::mem::transmute(orig_addr) };

    if !data.is_null() {
        let attrib = unsafe { (*data).attribute };
        if attrib == WCA_ACCENT_POLICY
            && let Some(mut policy) = unsafe { lookup_policy(hwnd as usize as u64) }
        {
            let mut override_data = WindowCompositionAttribData {
                attribute: WCA_ACCENT_POLICY,
                data: (&mut policy as *mut AccentPolicy).cast(),
                size_of_data: core::mem::size_of::<AccentPolicy>(),
            };
            return unsafe { orig(hwnd, &mut override_data) };
        }
    }

    unsafe { orig(hwnd, data) }
}

unsafe fn is_own_hook_module(addr: usize) -> bool {
    let mut hmod: *mut c_void = ptr::null_mut();
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr as *const u16,
            &mut hmod,
        )
    };
    if ok == 0 || hmod.is_null() {
        return false;
    }
    let mut buf = [0u16; 320];
    let len = unsafe { GetModuleFileNameW(hmod, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if len < HOOK_DLL_SUBSTR.len() || len >= buf.len() {
        return false;
    }
    for start in 0..=(len - HOOK_DLL_SUBSTR.len()) {
        let mut matched = true;
        for (i, &want) in HOOK_DLL_SUBSTR.iter().enumerate() {
            let mut ch = buf[start + i];
            if (b'A' as u16..=b'Z' as u16).contains(&ch) {
                ch += 32;
            }
            if ch != want {
                matched = false;
                break;
            }
        }
        if matched {
            return true;
        }
    }
    false
}

unsafe fn is_thumbnail_wnd(hwnd: isize) -> bool {
    let mut buf = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len as usize != THUMB_CLASS_W.len() {
        return false;
    }
    buf[..THUMB_CLASS_W.len()] == *THUMB_CLASS_W
}

unsafe fn get_thumb_control() -> Option<*const SharedThumbControl> {
    let existing = THUMB_MAP_VIEW.load(Ordering::Acquire);
    if existing != 0 {
        return Some(existing as *const SharedThumbControl);
    }
    unsafe {
        let h = OpenFileMappingW(FILE_MAP_READ_WRITE, 0, THUMB_MAPPING_NAME_W.as_ptr());
        if h.is_null() {
            return None;
        }
        let view = MapViewOfFile(
            h,
            FILE_MAP_READ_WRITE,
            0,
            0,
            core::mem::size_of::<SharedThumbControl>(),
        );
        if view.is_null() {
            CloseHandle(h);
            return None;
        }
        let ctrl = &*(view as *const SharedThumbControl);
        if ctrl.magic != THUMB_MAGIC || ctrl.version != THUMB_VERSION {
            UnmapViewOfFile(view);
            CloseHandle(h);
            return None;
        }
        if THUMB_MAP_VIEW
            .compare_exchange(0, view as usize, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            THUMB_MAP_HANDLE.store(h as usize, Ordering::Release);
            Some(view as *const SharedThumbControl)
        } else {
            UnmapViewOfFile(view);
            CloseHandle(h);
            let cur = THUMB_MAP_VIEW.load(Ordering::Acquire);
            if cur != 0 {
                Some(cur as *const SharedThumbControl)
            } else {
                None
            }
        }
    }
}

unsafe fn should_cloak_thumbnails() -> bool {
    let Some(ptr) = (unsafe { get_thumb_control() }) else {
        return false;
    };
    let ctrl = unsafe { &*ptr };
    if ctrl.magic != THUMB_MAGIC || ctrl.version != THUMB_VERSION {
        return false;
    }
    if ctrl.cloak_enabled.load(Ordering::Acquire) == 0 {
        return false;
    }
    let hb = ctrl.heartbeat_tick.load(Ordering::Acquire);
    let now = unsafe { GetTickCount64() };
    hb != 0 && now.wrapping_sub(hb) <= THUMB_HEARTBEAT_TIMEOUT_MS
}

/// Applies in-process DWMWA_CLOAK + WS_EX_TRANSPARENT on Explorer's `TaskListThumbnailWnd`
/// without mutating visibility, position, or window region (0 flicker, 0 fight loop).
unsafe fn sync_thumbnail_cloak(hwnd: isize) {
    if IN_THUMB_SYNC
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let want_cloak = unsafe { should_cloak_thumbnails() };
    let mut cloaked: i32 = 0;
    let got_attr = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut i32).cast(),
            core::mem::size_of::<i32>() as u32,
        )
    };
    if got_attr != 0 || (cloaked != 0) != want_cloak {
        let val: i32 = if want_cloak { 1 } else { 0 };
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_CLOAK,
                (&val as *const i32).cast(),
                core::mem::size_of::<i32>() as u32,
            );
        }
    }
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    if want_cloak {
        if (ex & WS_EX_TRANSPARENT) == 0 {
            unsafe {
                let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex | WS_EX_TRANSPARENT);
            }
        }
    } else if (ex & WS_EX_TRANSPARENT) != 0 {
        unsafe {
            let _ = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, ex & !WS_EX_TRANSPARENT);
        }
    }
    IN_THUMB_SYNC.store(false, Ordering::Release);
}
