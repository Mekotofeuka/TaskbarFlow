#![allow(non_snake_case, clippy::missing_safety_doc)]

use core::ffi::c_void;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, AtomicUsize, Ordering};

const DLL_PROCESS_ATTACH: u32 = 1;
const WCA_ACCENT_POLICY: u32 = 19;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
const PAGE_NOACCESS: u32 = 0x01;
const PAGE_GUARD: u32 = 0x100;
const MEM_COMMIT: u32 = 0x1000;
const FILE_MAP_READ_WRITE: u32 = 0x0006;
const GET_MODULE_HANDLE_EX_FLAG_PIN: u32 = 0x0001;
const GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT: u32 = 0x0002;
const GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS: u32 = 0x0004;
const CLSCTX_INPROC_AND_LOCAL: u32 = 0x5;
const VK_SHIFT: i32 = 0x10;

pub const POLICY_MAGIC: u32 = 0x5446_5032; // "TFP2"
pub const POLICY_VERSION: u32 = 2;
pub const MAX_TASKBAR_POLICIES: usize = 16;
const HEARTBEAT_TIMEOUT_MS: u64 = 4_000;

const THUMB_MAGIC: u32 = 0x5446_5431; // "TFT1"
const THUMB_VERSION: u32 = 1;
const THUMB_SYNC_MAGIC: usize = 0x5446_5448; // "TFTH"
const THUMB_HEARTBEAT_TIMEOUT_MS: u64 = 5_000;

const TRAY_PREF_MAGIC: u32 = 0x5446_5052; // "TFPR"
const TRAY_PREF_VERSION: u32 = 1;
const TRAY_PREF_SYNC_MAGIC: usize = 0x5446_5052; // "TFPR"
const OVERFLOW_SYNC_MAGIC: usize = 0x5446_4F56; // "TFOV"
const OVERFLOW_HEARTBEAT_TIMEOUT_MS: u64 = 5_000;

const HIDDEN_SHM_MAGIC: u32 = 0x5446_4857; // "TFHW"
const HIDDEN_SHM_VERSION: u32 = 1;
const HIDDEN_SYNC_MAGIC: usize = 0x5446_4857; // "TFHW"
const MAX_HIDDEN_WINDOWS: usize = 64;
const HIDDEN_WAIT_TIMEOUT_MS: u32 = 10_000;
const HIDDEN_HANG_TIMEOUT_MS: u64 = 10_000;
const HIDDEN_FAST_HANG_MS: u64 = 5_000;
const HIDDEN_MODE_KEEP_ALT_TAB: u32 = 2;

const PROCESS_SYNCHRONIZE: u32 = 0x0010_0000;
const WT_EXECUTEONLYONCE: u32 = 0x0000_0008;
const COINIT_APARTMENTTHREADED: u32 = 0x2;
const CLSCTX_INPROC_SERVER: u32 = 0x1;
const SW_SHOW: i32 = 5;
const SW_RESTORE: i32 = 9;
const SMTO_ABORTIFHUNG: u32 = 0x0002;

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
struct SharedTrayPrefCmd {
    magic: u32,
    version: u32,
    suppress_overflow: AtomicU32,
    seq: AtomicU32,
    done_seq: AtomicU32,
    result_hr: AtomicI32,
    heartbeat_tick: AtomicU64,
    owner_hwnd: u64,
    uid: u32,
    preference: u32,
    guid_data1: u32,
    guid_data2: u16,
    guid_data3: u16,
    guid_data4: [u8; 8],
    flags_a: u32,
    index_b: u32,
    callback_msg: u32,
    reserved_d: u32,
    reserved_e: u32,
    reserved_f: u32,
    exe_name: [u16; 260],
    icon_text: [u16; 260],
    notification_id: [u16; 128],
}

const _: () = assert!(core::mem::size_of::<SharedTrayPrefCmd>() == 1384);

#[repr(C)]
#[derive(Clone, Copy)]
struct HiddenWindowSlot {
    hwnd: u64,
    owner_pid: u32,
    hide_mode: u32,
    was_maximized: u32,
    _pad: u32,
}

#[repr(C)]
struct SharedHiddenTable {
    magic: u32,
    version: u32,
    table_size: u32,
    daemon_pid: AtomicU32,
    daemon_ipc_hwnd: AtomicU64,
    heartbeat_tick: AtomicU64,
    seq: AtomicU32,
    recovered_flag: AtomicU32,
    count: AtomicU32,
    _pad: u32,
    entries: [HiddenWindowSlot; MAX_HIDDEN_WINDOWS],
}

const _: () = assert!(core::mem::size_of::<HiddenWindowSlot>() == 24);
const _: () = assert!(core::mem::size_of::<SharedHiddenTable>() == 48 + 24 * MAX_HIDDEN_WINDOWS);

#[repr(C)]
struct ITaskbarListVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    hr_init: unsafe extern "system" fn(*mut c_void) -> i32,
    add_tab: unsafe extern "system" fn(*mut c_void, isize) -> i32,
    delete_tab: unsafe extern "system" fn(*mut c_void, isize) -> i32,
    activate_tab: usize,
    set_active_alt: usize,
}

#[repr(C)]
struct ITaskbarListRaw {
    vtbl: *const ITaskbarListVtbl,
}

const CLSID_TASKBAR_LIST: Guid = Guid {
    data1: 0x56FD_F344,
    data2: 0xFD6D,
    data3: 0x11D0,
    data4: [0x95, 0x8A, 0x00, 0x60, 0x97, 0xC9, 0xA0, 0x90],
};

const IID_ITASKBAR_LIST: Guid = Guid {
    data1: 0x56FD_F342,
    data2: 0xFD6D,
    data3: 0x11D0,
    data4: [0x95, 0x8A, 0x00, 0x60, 0x97, 0xC9, 0xA0, 0x90],
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct NotifyItemRaw {
    exe_name: *mut u16,
    icon_text: *mut u16,
    hicon: isize,
    hwnd: isize,
    preference: u32,
    uid: u32,
    guid_item: Guid,
    flags_a: u32,
    index_b: u32,
    callback_msg: u32,
    reserved_d: u32,
    reserved_e: u32,
    _pad1: u32,
    notification_id: *mut u16,
    reserved_f: u32,
    _pad2: u32,
}

const _: () = assert!(core::mem::size_of::<NotifyItemRaw>() == 96);

#[repr(C)]
struct ITrayNotifyWin8Vtbl {
    query_interface: unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> i32,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    register_callback: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut u32) -> i32,
    unregister_callback: unsafe extern "system" fn(*mut c_void, u32) -> i32,
    set_preference: unsafe extern "system" fn(*mut c_void, *const NotifyItemRaw) -> i32,
}

#[repr(C)]
struct ITrayNotifyWin8Raw {
    vtbl: *const ITrayNotifyWin8Vtbl,
}

#[repr(C)]
struct MemoryBasicInformation {
    base_address: *mut c_void,
    allocation_base: *mut c_void,
    allocation_protect: u32,
    _pad0: u32,
    region_size: usize,
    state: u32,
    protect: u32,
    ty: u32,
    _pad1: u32,
}

const _: () = assert!(core::mem::size_of::<MemoryBasicInformation>() == 48);

const CLSID_TRAY_NOTIFY: Guid = Guid {
    data1: 0x25DE_AD04,
    data2: 0x1EAC,
    data3: 0x4911,
    data4: [0x9E, 0x3A, 0xAD, 0x0A, 0x4A, 0xB5, 0x60, 0xFD],
};
const IID_ITRAY_NOTIFY_WIN8: Guid = Guid {
    data1: 0xD133_CE13,
    data2: 0x3537,
    data3: 0x48BA,
    data4: [0x93, 0xA7, 0xAF, 0xCD, 0x5D, 0x20, 0x53, 0xB4],
};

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

type WaitOrTimerCallbackFn = unsafe extern "system" fn(*mut c_void, u8);

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn GetCurrentProcessId() -> u32;
    fn GetModuleFileNameW(h_module: *mut c_void, buf: *mut u16, size: u32) -> u32;
    fn GetModuleHandleW(module_name: *const u16) -> *mut c_void;
    fn GetModuleHandleExW(flags: u32, module_name: *const u16, ph_module: *mut *mut c_void) -> i32;
    fn GetProcAddress(h_module: *mut c_void, proc_name: *const u8) -> *mut c_void;
    fn VirtualProtect(addr: *mut c_void, size: usize, new_protect: u32, old_protect: *mut u32) -> i32;
    fn VirtualQuery(addr: *const c_void, buf: *mut MemoryBasicInformation, len: usize) -> usize;
    fn FlushInstructionCache(h_process: *mut c_void, base_addr: *const c_void, size: usize) -> i32;
    fn OpenFileMappingW(desired_access: u32, inherit: i32, name: *const u16) -> *mut c_void;
    fn MapViewOfFile(mapping: *mut c_void, access: u32, off_hi: u32, off_lo: u32, bytes: usize) -> *mut c_void;
    fn UnmapViewOfFile(base: *const c_void) -> i32;
    fn CloseHandle(h: *mut c_void) -> i32;
    fn GetTickCount64() -> u64;
    fn OpenProcess(desired_access: u32, inherit: i32, process_id: u32) -> *mut c_void;
    fn RegisterWaitForSingleObject(
        ph_new_wait_object: *mut *mut c_void,
        h_object: *mut c_void,
        callback: WaitOrTimerCallbackFn,
        context: *mut c_void,
        milliseconds: u32,
        flags: u32,
    ) -> i32;
    fn UnregisterWaitEx(wait_handle: *mut c_void, completion_event: *mut c_void) -> i32;
}

#[link(name = "user32")]
unsafe extern "system" {
    fn CallNextHookEx(hhk: *mut c_void, code: i32, wparam: usize, lparam: isize) -> isize;
    fn GetClassNameW(hwnd: isize, buf: *mut u16, max_count: i32) -> i32;
    fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: isize, index: i32, new_long: isize) -> isize;
    fn GetAsyncKeyState(vkey: i32) -> i16;
    fn IsWindow(hwnd: isize) -> i32;
    fn IsIconic(hwnd: isize) -> i32;
    fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
    fn ShowWindowAsync(hwnd: isize, cmd_show: i32) -> i32;
    fn RemovePropW(hwnd: isize, lp_string: *const u16) -> *mut c_void;
    fn SendMessageTimeoutW(
        hwnd: isize,
        msg: u32,
        wparam: usize,
        lparam: isize,
        flags: u32,
        timeout_ms: u32,
        result: *mut usize,
    ) -> isize;
}

#[link(name = "ole32")]
unsafe extern "system" {
    fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> i32;
    fn CoUninitialize();
    fn CoCreateInstance(
        rclsid: *const Guid,
        p_unk_outer: *mut c_void,
        dw_cls_context: u32,
        riid: *const Guid,
        ppv: *mut *mut c_void,
    ) -> i32;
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
static TRAY_PREF_MAP_HANDLE: AtomicUsize = AtomicUsize::new(0);
static TRAY_PREF_MAP_VIEW: AtomicUsize = AtomicUsize::new(0);
static IN_TRAY_PREF: AtomicBool = AtomicBool::new(false);
static IN_OVERFLOW_SYNC: AtomicBool = AtomicBool::new(false);
static HIDDEN_MAP_HANDLE: AtomicUsize = AtomicUsize::new(0);
static HIDDEN_MAP_VIEW: AtomicUsize = AtomicUsize::new(0);
static HIDDEN_WAIT_HANDLE: AtomicUsize = AtomicUsize::new(0);
static HIDDEN_DAEMON_HANDLE: AtomicUsize = AtomicUsize::new(0);
static HIDDEN_WATCHED_PID: AtomicU32 = AtomicU32::new(0);
static HIDDEN_WATCH_LOCK: AtomicBool = AtomicBool::new(false);
static HIDDEN_RESTORING: AtomicBool = AtomicBool::new(false);
/// Cached true OS build number queried once per `explorer.exe` process via `ntdll!RtlGetVersion`.
static CACHED_WIN_BUILD: AtomicU32 = AtomicU32::new(0);
const WIN11_MIN_BUILD: u32 = 22_000;

#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

type RtlGetVersionFn = unsafe extern "system" fn(*mut RtlOsVersionInfoW) -> i32;

const NTDLL_W: &[u16] = &[
    b'n' as u16, b't' as u16, b'd' as u16, b'l' as u16, b'l' as u16, b'.' as u16,
    b'd' as u16, b'l' as u16, b'l' as u16, 0,
];

fn is_win11_build(build: u32) -> bool {
    build >= WIN11_MIN_BUILD
}

unsafe fn is_windows_11_or_newer() -> bool {
    let cached = CACHED_WIN_BUILD.load(Ordering::Acquire);
    if cached != 0 {
        return is_win11_build(cached);
    }
    let build = unsafe {
        let ntdll = GetModuleHandleW(NTDLL_W.as_ptr());
        if ntdll.is_null() {
            19045
        } else {
            let proc_addr = GetProcAddress(ntdll, c"RtlGetVersion".as_ptr().cast());
            if proc_addr.is_null() {
                19045
            } else {
                let rtl_get_version: RtlGetVersionFn = core::mem::transmute(proc_addr);
                let mut info: RtlOsVersionInfoW = core::mem::zeroed();
                info.dw_os_version_info_size = core::mem::size_of::<RtlOsVersionInfoW>() as u32;
                if rtl_get_version(&mut info) == 0 && info.dw_build_number > 0 {
                    info.dw_build_number
                } else {
                    19045
                }
            }
        }
    };
    CACHED_WIN_BUILD.store(build, Ordering::Release);
    is_win11_build(build)
}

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
const TRAY_PREF_MAPPING_NAME_W: &[u16] = &[
    b'L' as u16, b'o' as u16, b'c' as u16, b'a' as u16, b'l' as u16, b'\\' as u16,
    b'T' as u16, b'a' as u16, b's' as u16, b'k' as u16, b'b' as u16, b'a' as u16,
    b'r' as u16, b'F' as u16, b'l' as u16, b'o' as u16, b'w' as u16, b'_' as u16,
    b'T' as u16, b'r' as u16, b'a' as u16, b'y' as u16, b'P' as u16, b'r' as u16,
    b'e' as u16, b'f' as u16, b'_' as u16, b'v' as u16, b'1' as u16, 0,
];
const OVERFLOW_CLASS_W: &[u16] = &[
    b'N' as u16, b'o' as u16, b't' as u16, b'i' as u16, b'f' as u16, b'y' as u16,
    b'I' as u16, b'c' as u16, b'o' as u16, b'n' as u16, b'O' as u16, b'v' as u16,
    b'e' as u16, b'r' as u16, b'f' as u16, b'l' as u16, b'o' as u16, b'w' as u16,
    b'W' as u16, b'i' as u16, b'n' as u16, b'd' as u16, b'o' as u16, b'w' as u16,
];
const IMMERSIVE_PFN_PREFIX_W: &[u16] = &[
    b'w' as u16, b'i' as u16, b'n' as u16, b'd' as u16, b'o' as u16, b'w' as u16,
    b's' as u16, b'.' as u16, b'i' as u16, b'm' as u16, b'm' as u16, b'e' as u16,
    b'r' as u16, b's' as u16, b'i' as u16, b'v' as u16, b'e' as u16, b'c' as u16,
    b'o' as u16, b'n' as u16, b't' as u16, b'r' as u16, b'o' as u16, b'l' as u16,
    b'p' as u16, b'a' as u16, b'n' as u16, b'e' as u16, b'l' as u16,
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
        if cwp.message == WM_NULL && cwp.wparam == TRAY_PREF_SYNC_MAGIC {
            unsafe { process_tray_pref_cmd() };
        }
        if cwp.message == WM_NULL && cwp.wparam == HIDDEN_SYNC_MAGIC {
            unsafe { sync_hidden_watcher() };
        }
        let thumb_interesting = cwp.message == WM_SHOWWINDOW
            || cwp.message == WM_WINDOWPOSCHANGING
            || (cwp.message == WM_NULL && cwp.wparam == THUMB_SYNC_MAGIC);
        if thumb_interesting && cwp.hwnd != 0 && unsafe { is_thumbnail_wnd(cwp.hwnd) } {
            unsafe { sync_thumbnail_cloak(cwp.hwnd) };
        }
        let ov_interesting = cwp.message == WM_SHOWWINDOW
            || cwp.message == WM_WINDOWPOSCHANGING
            || (cwp.message == WM_NULL && cwp.wparam == OVERFLOW_SYNC_MAGIC);
        if ov_interesting && cwp.hwnd != 0 && unsafe { is_overflow_wnd(cwp.hwnd) } {
            unsafe { sync_overflow_cloak(cwp.hwnd) };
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

unsafe fn is_overflow_wnd(hwnd: isize) -> bool {
    let mut buf = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
    if len as usize != OVERFLOW_CLASS_W.len() {
        return false;
    }
    buf[..OVERFLOW_CLASS_W.len()] == *OVERFLOW_CLASS_W
}

static TRAY_PREF_OPEN_FAIL_TICK: AtomicU64 = AtomicU64::new(0);
const TRAY_PREF_OPEN_RETRY_MS: u64 = 5000;

struct AtomicFlagGuard(&'static AtomicBool);

impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Atomically writes 2 bytes using a single x86-64 16-bit store (avoids SMP torn patch).
/// Caller MUST verify `((ptr as usize) & 63) != 63` so the store stays within one cache line.
#[inline]
unsafe fn atomic_write_u16(ptr: *mut u8, bytes: [u8; 2]) {
    let val = u16::from_le_bytes(bytes);
    unsafe {
        core::arch::asm!(
            "mov word ptr [{p}], {v:x}",
            p = in(reg) ptr,
            v = in(reg) val,
            options(nostack, preserves_flags)
        );
    }
}

struct PatchRestoreGuard {
    patch_ptr: *mut u8,
    orig: [u8; 2],
    old_prot: u32,
}

impl Drop for PatchRestoreGuard {
    fn drop(&mut self) {
        unsafe {
            atomic_write_u16(self.patch_ptr, self.orig);
            let _ = FlushInstructionCache(GetCurrentProcess(), self.patch_ptr.cast(), 2);
            let mut tmp: u32 = 0;
            let _ = VirtualProtect(self.patch_ptr.cast(), 2, self.old_prot, &mut tmp);
        }
    }
}

unsafe fn get_tray_pref_cmd() -> Option<*const SharedTrayPrefCmd> {
    let existing = TRAY_PREF_MAP_VIEW.load(Ordering::Acquire);
    if existing != 0 {
        return Some(existing as *const SharedTrayPrefCmd);
    }
    let last_fail = TRAY_PREF_OPEN_FAIL_TICK.load(Ordering::Acquire);
    if last_fail != 0 {
        let now = unsafe { GetTickCount64() };
        if now.wrapping_sub(last_fail) < TRAY_PREF_OPEN_RETRY_MS {
            return None;
        }
    }
    unsafe {
        let h = OpenFileMappingW(FILE_MAP_READ_WRITE, 0, TRAY_PREF_MAPPING_NAME_W.as_ptr());
        if h.is_null() {
            TRAY_PREF_OPEN_FAIL_TICK.store(GetTickCount64(), Ordering::Release);
            return None;
        }
        let view = MapViewOfFile(
            h,
            FILE_MAP_READ_WRITE,
            0,
            0,
            core::mem::size_of::<SharedTrayPrefCmd>(),
        );
        if view.is_null() {
            CloseHandle(h);
            TRAY_PREF_OPEN_FAIL_TICK.store(GetTickCount64(), Ordering::Release);
            return None;
        }
        let mut mbi: MemoryBasicInformation = core::mem::zeroed();
        let queried = VirtualQuery(
            view,
            &mut mbi,
            core::mem::size_of::<MemoryBasicInformation>(),
        );
        if queried == 0 || mbi.region_size < core::mem::size_of::<SharedTrayPrefCmd>() {
            UnmapViewOfFile(view);
            CloseHandle(h);
            TRAY_PREF_OPEN_FAIL_TICK.store(GetTickCount64(), Ordering::Release);
            return None;
        }
        let cmd_ptr = view as *const SharedTrayPrefCmd;
        let magic = ptr::read_volatile(ptr::addr_of!((*cmd_ptr).magic));
        let version = ptr::read_volatile(ptr::addr_of!((*cmd_ptr).version));
        if magic != TRAY_PREF_MAGIC || version != TRAY_PREF_VERSION {
            UnmapViewOfFile(view);
            CloseHandle(h);
            TRAY_PREF_OPEN_FAIL_TICK.store(GetTickCount64(), Ordering::Release);
            return None;
        }
        TRAY_PREF_OPEN_FAIL_TICK.store(0, Ordering::Release);
        if TRAY_PREF_MAP_VIEW
            .compare_exchange(0, view as usize, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            TRAY_PREF_MAP_HANDLE.store(h as usize, Ordering::Release);
            Some(cmd_ptr)
        } else {
            UnmapViewOfFile(view);
            CloseHandle(h);
            let cur = TRAY_PREF_MAP_VIEW.load(Ordering::Acquire);
            if cur != 0 {
                Some(cur as *const SharedTrayPrefCmd)
            } else {
                None
            }
        }
    }
}

unsafe fn should_suppress_overflow() -> bool {
    let Some(ptr) = (unsafe { get_tray_pref_cmd() }) else {
        return false;
    };
    let magic = unsafe { ptr::read_volatile(ptr::addr_of!((*ptr).magic)) };
    let version = unsafe { ptr::read_volatile(ptr::addr_of!((*ptr).version)) };
    if magic != TRAY_PREF_MAGIC || version != TRAY_PREF_VERSION {
        return false;
    }
    if unsafe { (*ptr::addr_of!((*ptr).suppress_overflow)).load(Ordering::Acquire) } == 0 {
        return false;
    }
    let hb = unsafe { (*ptr::addr_of!((*ptr).heartbeat_tick)).load(Ordering::Acquire) };
    let now = unsafe { GetTickCount64() };
    hb != 0 && now.wrapping_sub(hb) <= OVERFLOW_HEARTBEAT_TIMEOUT_MS
}

/// Applies in-process DWMWA_CLOAK + WS_EX_TRANSPARENT on `NotifyIconOverflowWindow` while our
/// Liquid Glass tray overflow is enabled (Shift bypasses so native fallback stays accessible).
unsafe fn sync_overflow_cloak(hwnd: isize) {
    if unsafe { is_windows_11_or_newer() } {
        return;
    }
    if IN_OVERFLOW_SYNC
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _guard = AtomicFlagGuard(&IN_OVERFLOW_SYNC);
    unsafe { check_hidden_hang_fast() };
    let suppress = unsafe { should_suppress_overflow() };
    let want_cloak = suppress && unsafe { GetAsyncKeyState(VK_SHIFT) >= 0 };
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
}

unsafe fn is_in_main_exe(addr: usize) -> bool {
    let exe = unsafe { GetModuleHandleW(ptr::null()) };
    if exe.is_null() {
        return false;
    }
    let mut hmod: *mut c_void = ptr::null_mut();
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr as *const u16,
            &mut hmod,
        )
    };
    ok != 0 && hmod == exe
}

unsafe fn is_readable_immersive_pfn(addr: *const u16) -> bool {
    let mut mbi = MemoryBasicInformation {
        base_address: ptr::null_mut(),
        allocation_base: ptr::null_mut(),
        allocation_protect: 0,
        _pad0: 0,
        region_size: 0,
        state: 0,
        protect: 0,
        ty: 0,
        _pad1: 0,
    };
    let queried = unsafe {
        VirtualQuery(
            addr.cast(),
            &mut mbi,
            core::mem::size_of::<MemoryBasicInformation>(),
        )
    };
    if queried == 0 || mbi.state != MEM_COMMIT {
        return false;
    }
    if (mbi.protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
        return false;
    }
    let region_end = (mbi.base_address as usize).saturating_add(mbi.region_size);
    let need_bytes = IMMERSIVE_PFN_PREFIX_W.len() * 2;
    if (addr as usize).saturating_add(need_bytes) > region_end {
        return false;
    }
    for (i, &want) in IMMERSIVE_PFN_PREFIX_W.iter().enumerate() {
        let mut ch = unsafe { ptr::read_unaligned(addr.add(i)) };
        if (b'A' as u16..=b'Z' as u16).contains(&ch) {
            ch += 32;
        }
        if ch != want {
            return false;
        }
    }
    true
}

/// Dynamically locates the Win10 22H2 `windows.immersivecontrolpanel` PFN guard inside
/// `CTrayNotify::SetPreference` without hardcoded RVAs. Returns `(call_offset, short_jmp_rel8)`.
fn find_pfn_gate_offsets(
    code: &[u8],
    is_immersive_str_at: impl Fn(usize, i32) -> bool,
) -> Option<(usize, u8)> {
    let scan_end = code.len().min(180);
    if scan_end < 16 {
        return None;
    }
    for i in 0..scan_end.saturating_sub(7) {
        let b0 = code[i];
        let b1 = code[i + 1];
        let b2 = code[i + 2];
        if (b0 == 0x48 || b0 == 0x4C) && b1 == 0x8D && (b2 & 0xC7) == 0x05 {
            let disp = i32::from_le_bytes([code[i + 3], code[i + 4], code[i + 5], code[i + 6]]);
            if !is_immersive_str_at(i + 7, disp) {
                continue;
            }
            // Locate `cmp eax, 2; je rel8` (`83 F8 02 74 <rel8>`) following the PFN string load.
            let fwd_end = (i + 48).min(code.len().saturating_sub(5));
            let mut allowed_off: Option<usize> = None;
            for j in (i + 7)..=fwd_end {
                if code[j] == 0x83
                    && code[j + 1] == 0xF8
                    && code[j + 2] == 0x02
                    && code[j + 3] == 0x74
                {
                    let rel = code[j + 4] as i8 as isize;
                    let target = (j as isize) + 5 + rel;
                    if target > j as isize && (target as usize) < code.len() {
                        allowed_off = Some(target as usize);
                        break;
                    }
                }
            }
            let allowed = allowed_off?;
            // Locate the preceding `call GetPackageFamilyName` (`E8 <rel32>`) right before `test eax, eax; jns`.
            let back_start = i.saturating_sub(48);
            for k in (back_start..i.saturating_sub(7)).rev() {
                if code[k] != 0xE8 {
                    continue;
                }
                let ok_tail = (k + 10 <= i
                    && code[k + 5] == 0x8B
                    && code[k + 6] == 0xD8
                    && code[k + 7] == 0x85
                    && code[k + 8] == 0xC0
                    && code[k + 9] == 0x79)
                    || (k + 8 <= i
                        && code[k + 5] == 0x85
                        && code[k + 6] == 0xC0
                        && code[k + 7] == 0x79);
                if ok_tail {
                    let delta = (allowed as isize) - (k as isize + 2);
                    if (1..=127).contains(&delta) {
                        return Some((k, delta as u8));
                    }
                }
            }
        }
    }
    None
}

unsafe fn readable_code_len(addr: *const u8, max_len: usize) -> usize {
    let mut mbi = MemoryBasicInformation {
        base_address: ptr::null_mut(),
        allocation_base: ptr::null_mut(),
        allocation_protect: 0,
        _pad0: 0,
        region_size: 0,
        state: 0,
        protect: 0,
        ty: 0,
        _pad1: 0,
    };
    let queried = unsafe {
        VirtualQuery(
            addr.cast(),
            &mut mbi,
            core::mem::size_of::<MemoryBasicInformation>(),
        )
    };
    if queried == 0 || mbi.state != MEM_COMMIT || (mbi.protect & (PAGE_NOACCESS | PAGE_GUARD)) != 0 {
        return 0;
    }
    let region_end = (mbi.base_address as usize).saturating_add(mbi.region_size);
    region_end.saturating_sub(addr as usize).min(max_len)
}

/// Executes `ITrayNotifyWin8::SetPreference` directly on Explorer's taskbar STA thread.
/// If the Win10 22H2 UWP PFN gate is present, temporarily skips it for the duration of this
/// synchronous single-thread call and immediately restores the original 2 bytes before returning.
unsafe fn process_tray_pref_cmd() {
    if IN_TRAY_PREF
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _guard = AtomicFlagGuard(&IN_TRAY_PREF);
    let Some(cmd_ptr) = (unsafe { get_tray_pref_cmd() }) else {
        return;
    };
    let magic = unsafe { ptr::read_volatile(ptr::addr_of!((*cmd_ptr).magic)) };
    let version = unsafe { ptr::read_volatile(ptr::addr_of!((*cmd_ptr).version)) };
    if magic != TRAY_PREF_MAGIC || version != TRAY_PREF_VERSION {
        return;
    }
    let seq_ref = unsafe { &*ptr::addr_of!((*cmd_ptr).seq) };
    let done_seq_ref = unsafe { &*ptr::addr_of!((*cmd_ptr).done_seq) };
    let result_hr_ref = unsafe { &*ptr::addr_of!((*cmd_ptr).result_hr) };

    let seq = seq_ref.load(Ordering::Acquire);
    if seq == 0 || seq == done_seq_ref.load(Ordering::Acquire) {
        return;
    }

    // Seqlock-style volatile snapshot so concurrent SHM writes can never produce a torn command.
    let (
        mut exe_buf,
        mut txt_buf,
        mut nid_buf,
        owner_hwnd,
        preference,
        uid,
        guid_data1,
        guid_data2,
        guid_data3,
        guid_data4,
        flags_a,
        index_b,
        callback_msg,
        reserved_d,
        reserved_e,
        reserved_f,
    ) = unsafe {
        (
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).exe_name)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).icon_text)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).notification_id)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).owner_hwnd)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).preference)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).uid)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).guid_data1)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).guid_data2)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).guid_data3)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).guid_data4)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).flags_a)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).index_b)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).callback_msg)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).reserved_d)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).reserved_e)),
            ptr::read_volatile(ptr::addr_of!((*cmd_ptr).reserved_f)),
        )
    };
    core::sync::atomic::fence(Ordering::Acquire);
    if seq_ref.load(Ordering::Acquire) != seq {
        // Writer started a newer command mid-copy; discard torn snapshot.
        return;
    }

    let mut raw_tn: *mut c_void = ptr::null_mut();
    let create_hr = unsafe {
        CoCreateInstance(
            &CLSID_TRAY_NOTIFY,
            ptr::null_mut(),
            CLSCTX_INPROC_AND_LOCAL,
            &IID_ITRAY_NOTIFY_WIN8,
            &mut raw_tn,
        )
    };
    let hr = if create_hr >= 0 && !raw_tn.is_null() {
        let tn = raw_tn as *mut ITrayNotifyWin8Raw;
        let vtbl = unsafe { &*(*tn).vtbl };
        exe_buf[259] = 0;
        txt_buf[259] = 0;
        nid_buf[127] = 0;
        let item = NotifyItemRaw {
            exe_name: exe_buf.as_mut_ptr(),
            icon_text: txt_buf.as_mut_ptr(),
            hicon: 0,
            hwnd: owner_hwnd as usize as isize,
            preference,
            uid,
            guid_item: Guid {
                data1: guid_data1,
                data2: guid_data2,
                data3: guid_data3,
                data4: guid_data4,
            },
            flags_a,
            index_b,
            callback_msg,
            reserved_d,
            reserved_e,
            _pad1: 0,
            notification_id: if nid_buf[0] == 0 {
                ptr::null_mut()
            } else {
                nid_buf.as_mut_ptr()
            },
            reserved_f,
            _pad2: 0,
        };

        let set_pref_addr = vtbl.set_preference as usize;
        let mut _patch_guard: Option<PatchRestoreGuard> = None;
        // Win10 22H2 UWP PFN gate patch is strictly Win10-only; never patch Explorer bytes on Win11+.
        if !unsafe { is_windows_11_or_newer() } && unsafe { is_in_main_exe(set_pref_addr) } {
            let fn_ptr = set_pref_addr as *const u8;
            let code_len = unsafe { readable_code_len(fn_ptr, 200) };
            let code = unsafe { core::slice::from_raw_parts(fn_ptr, code_len) };
            if let Some((patch_off, rel8)) = find_pfn_gate_offsets(code, |next_off, disp| {
                let target = (set_pref_addr as isize)
                    .wrapping_add(next_off as isize)
                    .wrapping_add(disp as isize) as *const u16;
                unsafe { is_readable_immersive_pfn(target) }
            }) {
                let target_off = patch_off + 2 + rel8 as usize;
                let patch_ptr = unsafe { fn_ptr.add(patch_off) as *mut u8 };
                // Ensure the 16-bit write never crosses a 64-byte cache line and lands on `mov ebx, E_INVALIDARG`.
                let same_cache_line = ((patch_ptr as usize) & 63) != 63;
                let valid_target = target_off + 5 <= code.len()
                    && code[target_off..target_off + 5] == [0xBB, 0x57, 0x00, 0x07, 0x80];
                if same_cache_line && valid_target {
                    let mut old_prot: u32 = 0;
                    if unsafe {
                        VirtualProtect(
                            patch_ptr.cast(),
                            2,
                            PAGE_EXECUTE_READWRITE,
                            &mut old_prot,
                        )
                    } != 0
                    {
                        let orig = unsafe { [*patch_ptr, *patch_ptr.add(1)] };
                        unsafe {
                            atomic_write_u16(patch_ptr, [0xEB, rel8]);
                            let _ = FlushInstructionCache(GetCurrentProcess(), patch_ptr.cast(), 2);
                        }
                        _patch_guard = Some(PatchRestoreGuard {
                            patch_ptr,
                            orig,
                            old_prot,
                        });
                    }
                }
            }
        }

        let call_hr = unsafe { (vtbl.set_preference)(raw_tn, &item) };
        drop(_patch_guard);
        unsafe { (vtbl.release)(raw_tn) };
        call_hr
    } else {
        create_hr
    };

    result_hr_ref.store(hr, Ordering::Release);
    done_seq_ref.store(seq, Ordering::Release);
}

// ============================================================================
// Explorer-side Kernel-Wait Auto-Recovery for Minimized-to-Tray Windows
// ============================================================================

const HIDDEN_MAPPING_NAME_W: &[u16] = &[
    b'L' as u16, b'o' as u16, b'c' as u16, b'a' as u16, b'l' as u16, b'\\' as u16,
    b'T' as u16, b'a' as u16, b's' as u16, b'k' as u16, b'b' as u16, b'a' as u16,
    b'r' as u16, b'F' as u16, b'l' as u16, b'o' as u16, b'w' as u16, b'_' as u16,
    b'H' as u16, b'i' as u16, b'd' as u16, b'd' as u16, b'e' as u16, b'n' as u16,
    b'W' as u16, b'i' as u16, b'n' as u16, b'd' as u16, b'o' as u16, b'w' as u16,
    b's' as u16, b'_' as u16, b'v' as u16, b'1' as u16, 0,
];

const HIDDEN_PROP_W: &[u16] = &[
    b'T' as u16, b'a' as u16, b's' as u16, b'k' as u16, b'b' as u16, b'a' as u16,
    b'r' as u16, b'F' as u16, b'l' as u16, b'o' as u16, b'w' as u16, b'_' as u16,
    b'H' as u16, b'i' as u16, b'd' as u16, b'd' as u16, b'e' as u16, b'n' as u16,
    b'T' as u16, b'o' as u16, b'T' as u16, b'r' as u16, b'a' as u16, b'y' as u16, 0,
];

unsafe fn get_hidden_table() -> Option<*mut SharedHiddenTable> {
    let existing = HIDDEN_MAP_VIEW.load(Ordering::Acquire);
    if existing != 0 {
        return Some(existing as *mut SharedHiddenTable);
    }
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_READ_WRITE, 0, HIDDEN_MAPPING_NAME_W.as_ptr()) };
    if mapping.is_null() {
        return None;
    }
    let view = unsafe {
        MapViewOfFile(
            mapping,
            FILE_MAP_READ_WRITE,
            0,
            0,
            core::mem::size_of::<SharedHiddenTable>(),
        )
    };
    if view.is_null() {
        unsafe { CloseHandle(mapping) };
        return None;
    }
    if HIDDEN_MAP_VIEW
        .compare_exchange(0, view as usize, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
    {
        HIDDEN_MAP_HANDLE.store(mapping as usize, Ordering::Release);
        Some(view as *mut SharedHiddenTable)
    } else {
        unsafe {
            UnmapViewOfFile(view);
            CloseHandle(mapping);
        }
        let live = HIDDEN_MAP_VIEW.load(Ordering::Acquire);
        (live != 0).then_some(live as *mut SharedHiddenTable)
    }
}

unsafe fn valid_hidden_table() -> Option<*mut SharedHiddenTable> {
    let ptr = unsafe { get_hidden_table()? };
    let magic = unsafe { ptr::read_volatile(ptr::addr_of!((*ptr).magic)) };
    let version = unsafe { ptr::read_volatile(ptr::addr_of!((*ptr).version)) };
    let sz = unsafe { ptr::read_volatile(ptr::addr_of!((*ptr).table_size)) };
    if magic != HIDDEN_SHM_MAGIC
        || version != HIDDEN_SHM_VERSION
        || sz != core::mem::size_of::<SharedHiddenTable>() as u32
    {
        return None;
    }
    Some(ptr)
}

unsafe fn add_taskbar_tab_in_explorer(hwnd: isize) {
    let co_hr = unsafe { CoInitializeEx(ptr::null_mut(), COINIT_APARTMENTTHREADED) };
    let need_uninit = co_hr >= 0;
    let mut raw: *mut c_void = ptr::null_mut();
    let hr = unsafe {
        CoCreateInstance(
            &CLSID_TASKBAR_LIST,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_ITASKBAR_LIST,
            &mut raw,
        )
    };
    if hr >= 0 && !raw.is_null() {
        let obj = raw as *mut ITaskbarListRaw;
        let vtbl = unsafe { &*(*obj).vtbl };
        if unsafe { (vtbl.hr_init)(raw) } >= 0 {
            let _ = unsafe { (vtbl.add_tab)(raw, hwnd) };
        }
        unsafe { (vtbl.release)(raw) };
    }
    if need_uninit {
        unsafe { CoUninitialize() };
    }
}

unsafe fn restore_all_hidden_from_shm() {
    if HIDDEN_RESTORING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _guard = AtomicFlagGuard(&HIDDEN_RESTORING);

    let Some(ptr) = (unsafe { valid_hidden_table() }) else {
        return;
    };
    let count = unsafe { (*ptr::addr_of!((*ptr).count)).load(Ordering::Acquire) } as usize;
    if count == 0 {
        return;
    }
    let n = count.min(MAX_HIDDEN_WINDOWS);
    let mut snapshot = [HiddenWindowSlot {
        hwnd: 0,
        owner_pid: 0,
        hide_mode: 0,
        was_maximized: 0,
        _pad: 0,
    }; MAX_HIDDEN_WINDOWS];
    for (i, dst) in snapshot.iter_mut().take(n).enumerate() {
        *dst = unsafe { ptr::read_volatile(ptr::addr_of!((*ptr).entries[i])) };
    }

    for slot in snapshot.iter().take(n) {
        let hwnd = slot.hwnd as isize;
        if hwnd == 0 || unsafe { IsWindow(hwnd) } == 0 {
            continue;
        }
        let mut live_pid: u32 = 0;
        unsafe { GetWindowThreadProcessId(hwnd, &mut live_pid) };
        if slot.owner_pid != 0 && live_pid != slot.owner_pid {
            continue;
        }
        unsafe {
            let _ = RemovePropW(hwnd, HIDDEN_PROP_W.as_ptr());
        }
        if slot.hide_mode == HIDDEN_MODE_KEEP_ALT_TAB {
            unsafe {
                add_taskbar_tab_in_explorer(hwnd);
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
        } else {
            unsafe {
                let _ = ShowWindowAsync(hwnd, SW_SHOW);
                if IsIconic(hwnd) != 0 {
                    let _ = ShowWindowAsync(hwnd, SW_RESTORE);
                }
            }
        }
    }

    unsafe {
        (*ptr::addr_of!((*ptr).count)).store(0, Ordering::Release);
        (*ptr::addr_of!((*ptr).recovered_flag)).store(1, Ordering::Release);
        (*ptr::addr_of!((*ptr).seq)).fetch_add(1, Ordering::AcqRel);
    }
}

unsafe fn disarm_hidden_watcher_handles(close_daemon: bool) {
    let old_wait = HIDDEN_WAIT_HANDLE.swap(0, Ordering::AcqRel);
    if old_wait != 0 {
        unsafe {
            let _ = UnregisterWaitEx(old_wait as *mut c_void, ptr::null_mut());
        }
    }
    if close_daemon {
        HIDDEN_WATCHED_PID.store(0, Ordering::Release);
        let old_proc = HIDDEN_DAEMON_HANDLE.swap(0, Ordering::AcqRel);
        if old_proc != 0 {
            unsafe { CloseHandle(old_proc as *mut c_void) };
        }
    }
}

unsafe fn try_acquire_watch_lock() -> Option<AtomicFlagGuard> {
    for _ in 0..50_000 {
        if HIDDEN_WATCH_LOCK
            .compare_exchange_weak(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(AtomicFlagGuard(&HIDDEN_WATCH_LOCK));
        }
        core::hint::spin_loop();
    }
    None
}

unsafe extern "system" fn on_daemon_wait_fired(_ctx: *mut c_void, timed_out: u8) {
    let should_restore = {
        let Some(_guard) = (unsafe { try_acquire_watch_lock() }) else {
            return;
        };
        let old_wait = HIDDEN_WAIT_HANDLE.swap(0, Ordering::AcqRel);
        if old_wait != 0 {
            unsafe {
                let _ = UnregisterWaitEx(old_wait as *mut c_void, ptr::null_mut());
            }
        }

        if timed_out == 0 {
            unsafe { disarm_hidden_watcher_handles(true) };
            true
        } else {
            let Some(ptr) = (unsafe { valid_hidden_table() }) else {
                unsafe { disarm_hidden_watcher_handles(true) };
                return;
            };
            let count = unsafe { (*ptr::addr_of!((*ptr).count)).load(Ordering::Acquire) };
            let pid = unsafe { (*ptr::addr_of!((*ptr).daemon_pid)).load(Ordering::Acquire) };
            let watched_pid = HIDDEN_WATCHED_PID.load(Ordering::Acquire);
            if count == 0 || pid == 0 || pid != watched_pid {
                unsafe { disarm_hidden_watcher_handles(true) };
                return;
            }

            let hb = unsafe { (*ptr::addr_of!((*ptr).heartbeat_tick)).load(Ordering::Acquire) };
            let now = unsafe { GetTickCount64() };
            let stale = hb != 0 && now.wrapping_sub(hb) > HIDDEN_HANG_TIMEOUT_MS;
            let ipc_hwnd = if stale {
                (unsafe { (*ptr::addr_of!((*ptr).daemon_ipc_hwnd)).load(Ordering::Acquire) })
                    as isize
            } else {
                0
            };
            if !stale {
                let h_proc = HIDDEN_DAEMON_HANDLE.load(Ordering::Acquire) as *mut c_void;
                if !h_proc.is_null() {
                    let mut new_wait: *mut c_void = ptr::null_mut();
                    let ok = unsafe {
                        RegisterWaitForSingleObject(
                            &mut new_wait,
                            h_proc,
                            on_daemon_wait_fired,
                            ptr::null_mut(),
                            HIDDEN_WAIT_TIMEOUT_MS,
                            WT_EXECUTEONLYONCE,
                        )
                    };
                    if ok != 0 && !new_wait.is_null() {
                        HIDDEN_WAIT_HANDLE.store(new_wait as usize, Ordering::Release);
                    }
                }
                return;
            }
            // Drop lock before potentially 2s SendMessageTimeoutW, then re-check.
            drop(_guard);

            let mut res: usize = 0;
            let responsive = ipc_hwnd != 0
                && unsafe {
                    SendMessageTimeoutW(
                        ipc_hwnd,
                        WM_NULL,
                        0,
                        0,
                        SMTO_ABORTIFHUNG,
                        2_000,
                        &mut res,
                    )
                } != 0;
            let Some(_guard2) = (unsafe { try_acquire_watch_lock() }) else {
                return;
            };
            if HIDDEN_WATCHED_PID.load(Ordering::Acquire) != watched_pid {
                return;
            }
            if !responsive {
                unsafe { disarm_hidden_watcher_handles(true) };
                true
            } else {
                let h_proc = HIDDEN_DAEMON_HANDLE.load(Ordering::Acquire) as *mut c_void;
                if !h_proc.is_null() && HIDDEN_WAIT_HANDLE.load(Ordering::Acquire) == 0 {
                    let mut new_wait: *mut c_void = ptr::null_mut();
                    let ok = unsafe {
                        RegisterWaitForSingleObject(
                            &mut new_wait,
                            h_proc,
                            on_daemon_wait_fired,
                            ptr::null_mut(),
                            HIDDEN_WAIT_TIMEOUT_MS,
                            WT_EXECUTEONLYONCE,
                        )
                    };
                    if ok != 0 && !new_wait.is_null() {
                        HIDDEN_WAIT_HANDLE.store(new_wait as usize, Ordering::Release);
                    }
                }
                false
            }
        }
    };

    if should_restore {
        unsafe { restore_all_hidden_from_shm() };
    }
}

/// Fast non-blocking hang check when the user clicks `^` on the taskbar.
unsafe fn check_hidden_hang_fast() {
    let Some(ptr) = (unsafe { valid_hidden_table() }) else {
        return;
    };
    let count = unsafe { (*ptr::addr_of!((*ptr).count)).load(Ordering::Acquire) };
    if count == 0 {
        return;
    }
    let hb = unsafe { (*ptr::addr_of!((*ptr).heartbeat_tick)).load(Ordering::Acquire) };
    let now = unsafe { GetTickCount64() };
    if hb != 0 && now.wrapping_sub(hb) > HIDDEN_FAST_HANG_MS {
        let ipc_hwnd = unsafe { (*ptr::addr_of!((*ptr).daemon_ipc_hwnd)).load(Ordering::Acquire) } as isize;
        let mut res: usize = 0;
        let responsive = ipc_hwnd != 0
            && unsafe {
                SendMessageTimeoutW(
                    ipc_hwnd,
                    WM_NULL,
                    0,
                    0,
                    SMTO_ABORTIFHUNG,
                    300,
                    &mut res,
                )
            } != 0;
        if !responsive {
            if let Some(_g) = unsafe { try_acquire_watch_lock() } {
                unsafe { disarm_hidden_watcher_handles(true) };
            }
            unsafe { restore_all_hidden_from_shm() };
        }
    }
}

/// Arms or disarms the zero-CPU kernel wait on `TaskbarFlow.exe` inside `explorer.exe`.
unsafe fn sync_hidden_watcher() {
    let Some(_guard) = (unsafe { try_acquire_watch_lock() }) else {
        return;
    };

    let Some(ptr) = (unsafe { valid_hidden_table() }) else {
        unsafe { disarm_hidden_watcher_handles(true) };
        return;
    };
    let count = unsafe { (*ptr::addr_of!((*ptr).count)).load(Ordering::Acquire) };
    let pid = unsafe { (*ptr::addr_of!((*ptr).daemon_pid)).load(Ordering::Acquire) };
    if count == 0 || pid == 0 {
        unsafe { disarm_hidden_watcher_handles(true) };
        return;
    }

    if HIDDEN_WATCHED_PID.load(Ordering::Acquire) == pid
        && HIDDEN_WAIT_HANDLE.load(Ordering::Acquire) != 0
        && HIDDEN_DAEMON_HANDLE.load(Ordering::Acquire) != 0
    {
        return;
    }

    // Pin DLL permanently in explorer.exe before registering a threadpool callback (crucial on Win11).
    if !unsafe { pin_self() } {
        return;
    }

    unsafe { disarm_hidden_watcher_handles(true) };
    let h_proc = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if h_proc.is_null() {
        unsafe { restore_all_hidden_from_shm() };
        return;
    }

    HIDDEN_DAEMON_HANDLE.store(h_proc as usize, Ordering::Release);
    HIDDEN_WATCHED_PID.store(pid, Ordering::Release);

    let mut new_wait: *mut c_void = ptr::null_mut();
    let ok = unsafe {
        RegisterWaitForSingleObject(
            &mut new_wait,
            h_proc,
            on_daemon_wait_fired,
            ptr::null_mut(),
            HIDDEN_WAIT_TIMEOUT_MS,
            WT_EXECUTEONLYONCE,
        )
    };
    if ok != 0 && !new_wait.is_null() {
        HIDDEN_WAIT_HANDLE.store(new_wait as usize, Ordering::Release);
    } else {
        unsafe { disarm_hidden_watcher_handles(true) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pfn_gate_scanner_matches_win10_22h2_set_preference_and_rejects_junk() {
        // Real prologue bytes from Win10 22H2 19045.7807 explorer.exe CTrayNotify::SetPreference.
        let sample: [u8; 192] = [
            0x48, 0x89, 0x5c, 0x24, 0x08, 0x48, 0x89, 0x74, 0x24, 0x10, 0x48, 0x89, 0x7c, 0x24, 0x20, 0x55,
            0x41, 0x54, 0x41, 0x55, 0x41, 0x56, 0x41, 0x57, 0x48, 0x8b, 0xec, 0x48, 0x83, 0xec, 0x50, 0x48,
            0x8b, 0xfa, 0x4c, 0x8b, 0xf9, 0x48, 0x83, 0x65, 0xe0, 0x00, 0x48, 0x83, 0x65, 0xe8, 0x00, 0x48,
            0x83, 0x65, 0xf0, 0x00, 0x48, 0x8d, 0x4d, 0xe0, 0xe8, 0xef, 0xdb, 0xe1, 0xff, 0x48, 0x83, 0xce,
            0xff, 0x48, 0x89, 0x75, 0xe8, 0x48, 0x89, 0x75, 0xf0, 0x48, 0x8d, 0x4d, 0xe0, 0xe8, 0xce, 0x30,
            0x09, 0x00, 0x8b, 0xd8, 0x85, 0xc0, 0x79, 0x0a, 0x44, 0x8b, 0xc8, 0xba, 0xed, 0x01, 0x00, 0x00,
            0xeb, 0x36, 0xc7, 0x44, 0x24, 0x20, 0x01, 0x00, 0x00, 0x00, 0x44, 0x8b, 0xce, 0x4c, 0x8d, 0x05,
            0xac, 0x97, 0x17, 0x00, 0x8b, 0xd6, 0x48, 0x8b, 0x4d, 0xe0, 0x48, 0xff, 0x15, 0x2f, 0xa4, 0x13,
            0x00, 0x0f, 0x1f, 0x44, 0x00, 0x00, 0x83, 0xf8, 0x02, 0x74, 0x22, 0xbb, 0x05, 0x00, 0x07, 0x80,
            0x44, 0x8b, 0xcb, 0xba, 0xf1, 0x01, 0x00, 0x00, 0x4c, 0x8d, 0x05, 0xd1, 0x1f, 0x14, 0x00, 0x48,
            0x8b, 0x4d, 0x28, 0xe8, 0xd4, 0xec, 0xdf, 0xff, 0xe9, 0xd3, 0x01, 0x00, 0x00, 0xbb, 0x57, 0x00,
            0x07, 0x80, 0x44, 0x8b, 0x77, 0x20, 0x41, 0x81, 0xfe, 0x00, 0x80, 0x00, 0x00, 0x75, 0x19, 0x49,
        ];
        let found = find_pfn_gate_offsets(&sample, |_next, disp| disp == 0x0017_97ac);
        assert_eq!(found, Some((0x4d, 0x5e)));
        // Target offset 0x4d + 2 + 0x5e == 0xad (`mov ebx, E_INVALIDARG`).
        let (off, rel) = found.unwrap();
        let target = off + 2 + rel as usize;
        assert_eq!(target, 0xad);
        assert_eq!(&sample[target..target + 5], &[0xbb, 0x57, 0x00, 0x07, 0x80]);

        // Must never match if the string check fails or bytes are unrelated.
        assert_eq!(find_pfn_gate_offsets(&sample, |_, _| false), None);
        assert_eq!(find_pfn_gate_offsets(&[0x90; 192], |_, _| true), None);
    }

    #[test]
    fn win11_build_guard_disables_win10_patches() {
        assert!(!is_win11_build(19045));
        assert!(!is_win11_build(21999));
        assert!(is_win11_build(22000));
        assert!(is_win11_build(26100));
    }
}
