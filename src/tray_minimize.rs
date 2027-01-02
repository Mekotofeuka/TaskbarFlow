//! Minimize any top-level window into TaskbarFlow's tray overflow (`^`) with 4-tier auto-recovery:
//! 1. Explorer-side kernel wait (`RegisterWaitForSingleObject` inside `TaskbarFlowHook.dll`, 0% CPU).
//! 2. Explorer-side & watchdog deadlock/hang detection (active only while >=1 window is hidden).
//! 3. On-demand ultra-minimal companion watchdog (`--tray-watchdog`), spawned only while hidden > 0.
//! 4. In-kernel window property tag (`SetPropW`) + atomic JSON recovery snapshot on disk.

use crate::win32_api;
use serde::{Deserialize, Serialize};
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HLOCAL, HWND, LPARAM, LocalFree, WAIT_OBJECT_0, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoUninitialize,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, OpenFileMappingW, PAGE_READWRITE,
    UnmapViewOfFile,
};
use windows::Win32::System::ProcessStatus::GetModuleFileNameExW;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, CreateProcessW, DETACHED_PROCESS, OpenEventW, OpenProcess,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, ResetEvent,
    STARTUPINFOW, SetEvent, WaitForMultipleObjects,
};
use windows::Win32::UI::Shell::{ExtractIconExW, ITaskbarList, TaskbarList};
use windows::Win32::UI::WindowsAndMessaging::{
    CopyIcon, EnumWindows, FindWindowW, GA_ROOT, GCLP_HICON, GCLP_HICONSM, GW_OWNER, GWL_EXSTYLE,
    GWL_STYLE, GetAncestor, GetClassLongPtrW, GetClassNameW, GetPropW, GetWindow,
    GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, HICON,
    ICON_BIG, ICON_SMALL, ICON_SMALL2, IsIconic, IsWindow, IsWindowVisible, IsZoomed, PostMessageW,
    RemovePropW, SMTO_ABORTIFHUNG, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWMINNOACTIVE,
    SendMessageCallbackW, SendMessageTimeoutW, SetForegroundWindow, SetPropW, ShowWindowAsync,
    WM_CLOSE, WM_GETICON, WM_NULL, WS_CHILD, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, HSTRING, PCWSTR, PWSTR};

const HIDDEN_SHM_MAGIC: u32 = 0x5446_4857; // "TFHW"
const HIDDEN_SHM_VERSION: u32 = 1;
const HIDDEN_SYNC_MAGIC: usize = 0x5446_4857; // "TFHW"
const MAX_HIDDEN_WINDOWS: usize = 64;
const HIDDEN_MODE_HIDE: u32 = 1;
const HIDDEN_MODE_KEEP_ALT_TAB: u32 = 2;
const WATCHDOG_HANG_TIMEOUT_MS: u64 = 10_000;
const WATCHDOG_POLL_MS: u32 = 10_000;

const HIDDEN_MAPPING_NAME: PCWSTR = windows::core::w!("Local\\TaskbarFlow_HiddenWindows_v1");
const HIDDEN_PROP_NAME: PCWSTR = windows::core::w!("TaskbarFlow_HiddenToTray");

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MinimizeToTrayMode {
    Off,
    Hide,
    KeepAltTab,
}

impl MinimizeToTrayMode {
    pub fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "off" | "disabled" | "none" => Self::Off,
            "keep_alt_tab" | "alttab" | "safe" => Self::KeepAltTab,
            _ => Self::Hide,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Hide => "hide",
            Self::KeepAltTab => "keep_alt_tab",
        }
    }

    pub fn is_enabled(self) -> bool {
        self != Self::Off
    }

    fn shm_code(self) -> u32 {
        match self {
            Self::KeepAltTab => HIDDEN_MODE_KEEP_ALT_TAB,
            Self::Off | Self::Hide => HIDDEN_MODE_HIDE,
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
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

const _: () = assert!(std::mem::size_of::<HiddenWindowSlot>() == 24);
const _: () = assert!(std::mem::size_of::<SharedHiddenTable>() == 48 + 24 * MAX_HIDDEN_WINDOWS);

struct HiddenShm {
    _mapping: HANDLE,
    view: *mut SharedHiddenTable,
}

unsafe impl Send for HiddenShm {}
unsafe impl Sync for HiddenShm {}

static HIDDEN_SHM: OnceLock<HiddenShm> = OnceLock::new();
static DAEMON_IPC_HWND: AtomicU64 = AtomicU64::new(0);
static HIDDEN_COUNT_FAST: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HiddenWindowInfo {
    pub hwnd: isize,
    pub owner_pid: u32,
    pub title: String,
    pub exe_path: String,
    pub hide_mode: u32,
    pub was_maximized: bool,
}

#[derive(Debug, Clone)]
struct TrackedWindow {
    info: HiddenWindowInfo,
    /// True once we observed the window hidden/minimized at least once (avoids `ShowWindowAsync` races).
    observed_hidden: bool,
}

#[derive(Default)]
struct ManagerState {
    items: Vec<TrackedWindow>,
    watchdog_stop_event: Option<usize>,
    watchdog_pid: Option<u32>,
}

static MANAGER: OnceLock<Mutex<ManagerState>> = OnceLock::new();

fn manager() -> &'static Mutex<ManagerState> {
    MANAGER.get_or_init(|| Mutex::new(ManagerState::default()))
}

fn hidden_shm() -> Option<*mut SharedHiddenTable> {
    let shm = HIDDEN_SHM.get_or_init(|| {
        let size = std::mem::size_of::<SharedHiddenTable>() as u32;
        let mut sd = PSECURITY_DESCRIPTOR::default();
        let has_sd = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                windows::core::w!("D:(A;;GA;;;AU)"),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .is_ok()
        };
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: BOOL(0),
        };
        let mapping = unsafe {
            CreateFileMappingW(
                windows::Win32::Foundation::INVALID_HANDLE_VALUE,
                has_sd.then_some(&sa as *const SECURITY_ATTRIBUTES),
                PAGE_READWRITE,
                0,
                size,
                HIDDEN_MAPPING_NAME,
            )
            .unwrap_or_default()
        };
        if has_sd && !sd.0.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
        }
        if mapping.is_invalid() {
            return HiddenShm {
                _mapping: HANDLE::default(),
                view: std::ptr::null_mut(),
            };
        }
        let addr = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size as usize) };
        if addr.Value.is_null() {
            unsafe {
                let _ = CloseHandle(mapping);
            }
            return HiddenShm {
                _mapping: HANDLE::default(),
                view: std::ptr::null_mut(),
            };
        }
        let ptr = addr.Value as *mut SharedHiddenTable;
        unsafe {
            let valid = (*ptr).magic == HIDDEN_SHM_MAGIC
                && (*ptr).version == HIDDEN_SHM_VERSION
                && (*ptr).table_size == size;
            if !valid {
                std::ptr::write_bytes(ptr, 0, 1);
                (*ptr).magic = HIDDEN_SHM_MAGIC;
                (*ptr).version = HIDDEN_SHM_VERSION;
                (*ptr).table_size = size;
            }
            (*ptr)
                .daemon_pid
                .store(std::process::id(), Ordering::Release);
            (*ptr)
                .daemon_ipc_hwnd
                .store(DAEMON_IPC_HWND.load(Ordering::Acquire), Ordering::Release);
            (*ptr)
                .heartbeat_tick
                .store(GetTickCount64(), Ordering::Release);
        }
        HiddenShm {
            _mapping: mapping,
            view: ptr,
        }
    });
    (!shm.view.is_null()).then_some(shm.view)
}

pub fn set_daemon_ipc_hwnd(hwnd: HWND) {
    let raw = hwnd.0 as usize as u64;
    DAEMON_IPC_HWND.store(raw, Ordering::Release);
    if let Some(shm) = HIDDEN_SHM.get()
        && !shm.view.is_null()
    {
        unsafe {
            (*shm.view).daemon_ipc_hwnd.store(raw, Ordering::Release);
            (*shm.view)
                .daemon_pid
                .store(std::process::id(), Ordering::Release);
        }
    }
}

pub fn has_hidden_windows() -> bool {
    HIDDEN_COUNT_FAST.load(Ordering::Acquire) > 0
}

/// Refreshes the shared heartbeat only while at least one window is hidden (zero work when idle).
pub fn pulse_heartbeat() {
    if !has_hidden_windows() {
        return;
    }
    if let Some(shm) = HIDDEN_SHM.get()
        && !shm.view.is_null()
    {
        unsafe {
            (*shm.view)
                .heartbeat_tick
                .store(GetTickCount64(), Ordering::Release);
        }
    }
}

fn state_file_path() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    Some(
        PathBuf::from(local)
            .join("TaskbarFlow")
            .join("hidden_windows.json"),
    )
}

fn save_state_file(items: &[TrackedWindow]) {
    let Some(path) = state_file_path() else {
        return;
    };
    if items.is_empty() {
        let _ = std::fs::remove_file(&path);
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let snapshot: Vec<HiddenWindowInfo> = items.iter().map(|t| t.info.clone()).collect();
    if let Ok(json) = serde_json::to_string_pretty(&snapshot) {
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, json).is_ok() {
            let _ = std::fs::rename(&tmp, &path);
        }
    }
}

fn notify_explorer_hidden_sync() {
    unsafe {
        if let Ok(tray) = FindWindowW(windows::core::w!("Shell_TrayWnd"), PCWSTR::null())
            && !tray.is_invalid()
        {
            let _ = SendMessageCallbackW(
                tray,
                WM_NULL,
                WPARAM(HIDDEN_SYNC_MAGIC),
                LPARAM(0),
                None,
                0,
            );
        }
    }
}

fn publish_shm_and_disk(st: &mut ManagerState) {
    let n = st.items.len().min(MAX_HIDDEN_WINDOWS);
    HIDDEN_COUNT_FAST.store(n, Ordering::Release);

    if let Some(ptr) = hidden_shm() {
        unsafe {
            (*ptr)
                .daemon_pid
                .store(std::process::id(), Ordering::Release);
            (*ptr)
                .daemon_ipc_hwnd
                .store(DAEMON_IPC_HWND.load(Ordering::Acquire), Ordering::Release);
            (*ptr)
                .heartbeat_tick
                .store(GetTickCount64(), Ordering::Release);
            for (i, item) in st.items.iter().take(n).enumerate() {
                let slot = HiddenWindowSlot {
                    hwnd: item.info.hwnd as usize as u64,
                    owner_pid: item.info.owner_pid,
                    hide_mode: item.info.hide_mode,
                    was_maximized: u32::from(item.info.was_maximized),
                    _pad: 0,
                };
                std::ptr::write_volatile(&mut (*ptr).entries[i], slot);
            }
            (*ptr).recovered_flag.store(0, Ordering::Release);
            (*ptr).count.store(n as u32, Ordering::Release);
            (*ptr).seq.fetch_add(1, Ordering::AcqRel);
        }
    }

    save_state_file(&st.items);
    notify_explorer_hidden_sync();

    if n > 0 {
        ensure_watchdog_running(st);
    } else {
        stop_watchdog(st);
    }
}

fn watchdog_event_name(pid: u32) -> HSTRING {
    HSTRING::from(format!("Local\\TaskbarFlow_WatchdogStop_{pid}"))
}

fn is_process_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) else {
            return false;
        };
        let r = WaitForMultipleObjects(&[h], false, 0);
        let _ = CloseHandle(h);
        r == WAIT_TIMEOUT
    }
}

fn ensure_watchdog_running(st: &mut ManagerState) {
    if let Some(pid) = st.watchdog_pid
        && is_process_alive(pid)
    {
        return;
    }
    let daemon_pid = std::process::id();
    let ev_name = watchdog_event_name(daemon_pid);

    let ev_handle = if let Some(raw) = st.watchdog_stop_event {
        HANDLE(raw as *mut c_void)
    } else {
        let Ok(h) = (unsafe { CreateEventW(None, true, false, PCWSTR(ev_name.as_ptr())) }) else {
            return;
        };
        st.watchdog_stop_event = Some(h.0 as usize);
        h
    };
    unsafe {
        let _ = ResetEvent(ev_handle);
    }

    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let ipc_hwnd = DAEMON_IPC_HWND.load(Ordering::Acquire);
    let mut cmd_wide: Vec<u16> = format!(
        "\"{}\" --tray-watchdog {} {}",
        exe.display(),
        daemon_pid,
        ipc_hwnd
    )
    .encode_utf16()
    .chain(std::iter::once(0))
    .collect();

    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut pi = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR(cmd_wide.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW | DETACHED_PROCESS,
            None,
            PCWSTR::null(),
            &si,
            &mut pi,
        )
    };
    if ok.is_ok() {
        st.watchdog_pid = Some(pi.dwProcessId);
        unsafe {
            let _ = CloseHandle(pi.hThread);
            let _ = CloseHandle(pi.hProcess);
        }
    }
}

fn stop_watchdog(st: &mut ManagerState) {
    if let Some(raw) = st.watchdog_stop_event {
        unsafe {
            let _ = SetEvent(HANDLE(raw as *mut c_void));
        }
    }
    st.watchdog_pid = None;
}

fn with_taskbar_list<F: FnOnce(&ITaskbarList)>(f: F) {
    unsafe {
        let co_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let need_uninit = co_hr.is_ok();
        if let Ok(tb) = CoCreateInstance::<_, ITaskbarList>(&TaskbarList, None, CLSCTX_INPROC_SERVER)
            && tb.HrInit().is_ok()
        {
            f(&tb);
        }
        if need_uninit {
            CoUninitialize();
        }
    }
}

fn is_forbidden_class(cls: &str) -> bool {
    matches!(
        cls,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Progman"
            | "WorkerW"
            | "NotifyIconOverflowWindow"
            | "TaskbarFlowGlass"
            | "TaskbarFlowFlyout"
            | "TaskbarFlowPreview"
            | "TaskbarFlowMirror"
            | "TaskbarFlowMiniMon"
            | "TaskbarFlowIpcWnd"
            | "Windows.UI.Core.CoreWindow"
    )
}

fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize).saturating_add(1)];
    let got = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if got <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..got as usize])
        .trim()
        .to_string()
}

fn window_exe_path(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 520];
        let len = GetModuleFileNameExW(Some(h), None, &mut buf) as usize;
        let _ = CloseHandle(h);
        if len > 0 && len < buf.len() {
            String::from_utf16_lossy(&buf[..len])
        } else {
            String::new()
        }
    }
}

/// Extracts an owned `HICON` copy for a window (with EXE icon fallback for Chromium/Electron apps).
pub fn extract_window_icon_copy(hwnd: HWND, exe_path: &str) -> HICON {
    unsafe {
        let mut raw = HICON::default();
        if !hwnd.is_invalid() && IsWindow(Some(hwnd)).as_bool() {
            let mut res: usize = 0;
            for kind in [ICON_SMALL2, ICON_SMALL, ICON_BIG] {
                if SendMessageTimeoutW(
                    hwnd,
                    WM_GETICON,
                    WPARAM(kind as usize),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG,
                    100,
                    Some(&mut res),
                )
                .0 != 0
                    && res != 0
                {
                    raw = HICON(res as *mut c_void);
                    break;
                }
            }
            if raw.is_invalid() {
                let p = GetClassLongPtrW(hwnd, GCLP_HICONSM);
                if p != 0 {
                    raw = HICON(p as *mut c_void);
                }
            }
            if raw.is_invalid() {
                let p = GetClassLongPtrW(hwnd, GCLP_HICON);
                if p != 0 {
                    raw = HICON(p as *mut c_void);
                }
            }
            if !raw.is_invalid()
                && let Ok(copy) = CopyIcon(raw)
                && !copy.is_invalid()
            {
                return copy;
            }
        }

        if !exe_path.is_empty() {
            let wide = HSTRING::from(exe_path);
            let mut large = HICON::default();
            let mut small = HICON::default();
            let extracted = ExtractIconExW(
                PCWSTR(wide.as_ptr()),
                0,
                Some(&mut large),
                Some(&mut small),
                1,
            );
            if extracted > 0 {
                if !large.is_invalid() {
                    if !small.is_invalid() {
                        let _ = windows::Win32::UI::WindowsAndMessaging::DestroyIcon(small);
                    }
                    return large;
                }
                if !small.is_invalid() {
                    return small;
                }
            }
        }
        HICON::default()
    }
}

fn validate_target_window(raw_hwnd: HWND) -> Result<(HWND, u32), String> {
    if raw_hwnd.is_invalid() || !win32_api::is_valid_window(raw_hwnd) {
        return Err("window handle is invalid".to_string());
    }
    let hwnd = unsafe {
        let root = GetAncestor(raw_hwnd, GA_ROOT);
        if !root.is_invalid() { root } else { raw_hwnd }
    };
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 || pid == std::process::id() {
        return Err("cannot hide TaskbarFlow's own window".to_string());
    }
    let cls = window_class_name(hwnd);
    if is_forbidden_class(&cls) {
        return Err(format!("system window class '{cls}' is protected"));
    }
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 };
    let ex_style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
    if (style & WS_CHILD.0) != 0 {
        return Err("cannot hide a child window".to_string());
    }
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return Err("cannot hide a tool window".to_string());
    }
    let owner = unsafe { GetWindow(hwnd, GW_OWNER).unwrap_or_default() };
    if !owner.is_invalid() {
        return Err("cannot hide an owned popup/dialog".to_string());
    }
    if !unsafe { IsWindowVisible(hwnd).as_bool() } {
        return Err("window is already hidden".to_string());
    }
    Ok((hwnd, pid))
}

/// Hides a single top-level window into TaskbarFlow's `^` tray drawer.
pub fn hide_window(raw_hwnd: HWND, mode: MinimizeToTrayMode) -> Result<(), String> {
    if !mode.is_enabled() {
        return Err("minimize_to_tray_mode is off".to_string());
    }
    let (hwnd, pid) = validate_target_window(raw_hwnd)?;

    // Test UIPI / elevation BEFORE hiding: SetPropW fails with Access Denied on elevated windows.
    let mode_code = mode.shm_code();
    let prop_ok = unsafe { SetPropW(hwnd, HIDDEN_PROP_NAME, Some(HANDLE(mode_code as usize as *mut c_void))) };
    if prop_ok.is_err() {
        return Err("window belongs to an elevated process (UIPI protected)".to_string());
    }

    let was_maximized = unsafe { IsZoomed(hwnd).as_bool() };
    let exe_path = window_exe_path(pid);
    let mut title = window_title(hwnd);
    if title.is_empty() && !exe_path.is_empty() {
        title = std::path::Path::new(&exe_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("Window")
            .to_string();
    }

    {
        let Ok(mut st) = manager().lock() else {
            unsafe {
                let _ = RemovePropW(hwnd, HIDDEN_PROP_NAME);
            }
            return Err("internal lock poisoned".to_string());
        };
        if st.items.len() >= MAX_HIDDEN_WINDOWS {
            unsafe {
                let _ = RemovePropW(hwnd, HIDDEN_PROP_NAME);
            }
            return Err("hidden window limit reached (64)".to_string());
        }
        let raw_i = hwnd.0 as isize;
        if let Some(existing) = st.items.iter_mut().find(|t| t.info.hwnd == raw_i) {
            existing.info.title = title;
            existing.info.hide_mode = mode_code;
            existing.info.was_maximized = was_maximized;
            existing.observed_hidden = false;
        } else {
            st.items.push(TrackedWindow {
                info: HiddenWindowInfo {
                    hwnd: raw_i,
                    owner_pid: pid,
                    title,
                    exe_path,
                    hide_mode: mode_code,
                    was_maximized,
                },
                observed_hidden: false,
            });
        }
        // Arm all 4 recovery layers BEFORE hiding the window so a crash mid-hide never loses it.
        publish_shm_and_disk(&mut st);
    }

    match mode {
        MinimizeToTrayMode::KeepAltTab => {
            with_taskbar_list(|tb| unsafe {
                let _ = tb.DeleteTab(hwnd);
            });
            unsafe {
                let _ = ShowWindowAsync(hwnd, SW_SHOWMINNOACTIVE);
            }
        }
        MinimizeToTrayMode::Hide | MinimizeToTrayMode::Off => unsafe {
            let _ = ShowWindowAsync(hwnd, SW_HIDE);
        },
    }
    Ok(())
}

pub fn hide_windows(hwnds: &[HWND], mode: MinimizeToTrayMode) -> usize {
    let mut hidden = 0usize;
    for &h in hwnds {
        if hide_window(h, mode).is_ok() {
            hidden += 1;
        }
    }
    hidden
}

fn restore_single_hwnd(hwnd: HWND, owner_pid: u32, hide_mode: u32, focus: bool) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }
    if owner_pid != 0 {
        let mut live_pid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut live_pid));
        }
        if live_pid != owner_pid {
            return false;
        }
    }
    unsafe {
        let _ = RemovePropW(hwnd, HIDDEN_PROP_NAME);
    }
    if hide_mode == HIDDEN_MODE_KEEP_ALT_TAB {
        with_taskbar_list(|tb| unsafe {
            let _ = tb.AddTab(hwnd);
        });
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_RESTORE);
        }
    } else {
        unsafe {
            let _ = ShowWindowAsync(hwnd, SW_SHOW);
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
        }
    }
    if focus {
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
    }
    true
}

pub fn restore_window(hwnd: HWND) -> bool {
    let raw_i = hwnd.0 as isize;
    let removed = {
        let Ok(mut st) = manager().lock() else {
            return false;
        };
        let pos = st.items.iter().position(|t| t.info.hwnd == raw_i);
        let item = pos.map(|i| st.items.remove(i));
        if item.is_some() {
            publish_shm_and_disk(&mut st);
        }
        item
    };
    if let Some(tracked) = removed {
        restore_single_hwnd(hwnd, tracked.info.owner_pid, tracked.info.hide_mode, true)
    } else {
        // Fallback: if tagged on the window itself (e.g. after daemon restart), still restore it.
        let prop = unsafe { GetPropW(hwnd, HIDDEN_PROP_NAME) };
        if !prop.is_invalid() {
            let mode = prop.0 as usize as u32;
            restore_single_hwnd(hwnd, 0, mode, true)
        } else {
            false
        }
    }
}

pub fn restore_all() -> usize {
    let items: Vec<TrackedWindow> = {
        let Ok(mut st) = manager().lock() else {
            return 0;
        };
        if st.items.is_empty() {
            stop_watchdog(&mut st);
            return 0;
        }
        let drained = std::mem::take(&mut st.items);
        publish_shm_and_disk(&mut st);
        drained
    };
    let mut restored = 0usize;
    for item in items {
        let hwnd = HWND(item.info.hwnd as *mut c_void);
        if restore_single_hwnd(hwnd, item.info.owner_pid, item.info.hide_mode, false) {
            restored += 1;
        }
    }
    restored
}

pub fn close_hidden_window(hwnd: HWND) -> bool {
    let raw_i = hwnd.0 as isize;
    let removed = {
        let Ok(mut st) = manager().lock() else {
            return false;
        };
        let pos = st.items.iter().position(|t| t.info.hwnd == raw_i);
        let item = pos.map(|i| st.items.remove(i));
        if item.is_some() {
            publish_shm_and_disk(&mut st);
        }
        item
    };
    let Some(tracked) = removed else {
        return false;
    };
    // Show briefly before WM_CLOSE so unsaved-changes prompts are never hidden offscreen.
    let _ = restore_single_hwnd(hwnd, tracked.info.owner_pid, tracked.info.hide_mode, true);
    unsafe {
        let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
    }
    true
}

/// Removes windows that were closed or restored externally (e.g. Steam/Discord self-restore).
/// No-op with 0 syscalls when no windows are hidden.
pub fn prune_stale_windows() -> bool {
    if !has_hidden_windows() {
        return false;
    }
    let Ok(mut st) = manager().lock() else {
        return false;
    };
    if st.items.is_empty() {
        HIDDEN_COUNT_FAST.store(0, Ordering::Release);
        return false;
    }
    let mut changed = false;
    let mut i = 0;
    while i < st.items.len() {
        let hwnd = HWND(st.items[i].info.hwnd as *mut c_void);
        let valid = unsafe { IsWindow(Some(hwnd)).as_bool() };
        let pid_matches = if valid {
            let mut live_pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut live_pid));
            }
            live_pid == st.items[i].info.owner_pid
        } else {
            false
        };
        if !valid || !pid_matches {
            st.items.remove(i);
            changed = true;
            continue;
        }

        let is_still_hidden = if st.items[i].info.hide_mode == HIDDEN_MODE_KEEP_ALT_TAB {
            unsafe { IsIconic(hwnd).as_bool() }
        } else {
            !unsafe { IsWindowVisible(hwnd).as_bool() }
        };

        if !st.items[i].observed_hidden {
            if is_still_hidden {
                st.items[i].observed_hidden = true;
            }
        } else if !is_still_hidden {
            // App restored itself (e.g. via Alt+Tab or its own tray icon): ensure taskbar tab & drop entry.
            let mode = st.items[i].info.hide_mode;
            unsafe {
                let _ = RemovePropW(hwnd, HIDDEN_PROP_NAME);
            }
            if mode == HIDDEN_MODE_KEEP_ALT_TAB {
                with_taskbar_list(|tb| unsafe {
                    let _ = tb.AddTab(hwnd);
                });
            }
            st.items.remove(i);
            changed = true;
            continue;
        }

        // Refresh title if the app updated it while hidden.
        let fresh_title = window_title(hwnd);
        if !fresh_title.is_empty() && fresh_title != st.items[i].info.title {
            st.items[i].info.title = fresh_title;
            changed = true;
        }
        i += 1;
    }

    if changed {
        publish_shm_and_disk(&mut st);
    }
    changed
}

pub fn list_hidden_windows() -> Vec<HiddenWindowInfo> {
    let _ = prune_stale_windows();
    let Ok(st) = manager().lock() else {
        return Vec::new();
    };
    st.items.iter().map(|t| t.info.clone()).collect()
}

/// Lock-free emergency recovery invoked from the panic hook.
pub fn emergency_restore_all_from_shm() {
    let Some(shm) = HIDDEN_SHM.get() else {
        return;
    };
    if shm.view.is_null() {
        return;
    }
    unsafe { restore_all_from_table_ptr(shm.view) };
}

unsafe fn restore_all_from_table_ptr(ptr: *mut SharedHiddenTable) {
    let magic = unsafe { std::ptr::read_volatile(std::ptr::addr_of!((*ptr).magic)) };
    let version = unsafe { std::ptr::read_volatile(std::ptr::addr_of!((*ptr).version)) };
    let sz = unsafe { std::ptr::read_volatile(std::ptr::addr_of!((*ptr).table_size)) };
    if magic != HIDDEN_SHM_MAGIC
        || version != HIDDEN_SHM_VERSION
        || sz != std::mem::size_of::<SharedHiddenTable>() as u32
    {
        return;
    }
    let count = unsafe { (*ptr).count.load(Ordering::Acquire) } as usize;
    if count == 0 {
        return;
    }
    let n = count.min(MAX_HIDDEN_WINDOWS);
    let mut snapshot = [HiddenWindowSlot::default(); MAX_HIDDEN_WINDOWS];
    for (i, dst) in snapshot.iter_mut().take(n).enumerate() {
        *dst = unsafe { std::ptr::read_volatile(std::ptr::addr_of!((*ptr).entries[i])) };
    }
    for slot in snapshot.iter().take(n) {
        let hwnd = HWND(slot.hwnd as usize as *mut c_void);
        let _ = restore_single_hwnd(hwnd, slot.owner_pid, slot.hide_mode, false);
    }
    unsafe {
        (*ptr).count.store(0, Ordering::Release);
        (*ptr).recovered_flag.store(1, Ordering::Release);
        (*ptr).seq.fetch_add(1, Ordering::AcqRel);
    }
    HIDDEN_COUNT_FAST.store(0, Ordering::Release);
    if let Some(path) = state_file_path() {
        let _ = std::fs::remove_file(path);
    }
}

/// Scans disk snapshot + window properties on startup (or `--restore-hidden`) to rescue any orphaned windows.
pub fn recover_orphaned_windows_on_startup() -> usize {
    let mut restored = 0usize;

    // 1. Recover from disk snapshot (if any).
    if let Some(path) = state_file_path()
        && let Ok(text) = std::fs::read_to_string(&path)
        && let Ok(entries) = serde_json::from_str::<Vec<HiddenWindowInfo>>(&text)
    {
        for item in entries {
            let hwnd = HWND(item.hwnd as *mut c_void);
            if restore_single_hwnd(hwnd, item.owner_pid, item.hide_mode, false) {
                restored += 1;
            }
        }
        let _ = std::fs::remove_file(&path);
    }

    // 2. Scan all top-level windows for our in-kernel property tag (`TaskbarFlow_HiddenToTray`).
    let mut tagged: Vec<(HWND, u32)> = Vec::new();
    unsafe extern "system" fn enum_tagged(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let prop = unsafe { GetPropW(hwnd, HIDDEN_PROP_NAME) };
        if !prop.is_invalid() {
            let mode = prop.0 as usize as u32;
            let list = unsafe { &mut *(lparam.0 as *mut Vec<(HWND, u32)>) };
            list.push((hwnd, mode));
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(Some(enum_tagged), LPARAM(&mut tagged as *mut _ as isize));
    }
    for (hwnd, mode) in tagged {
        if restore_single_hwnd(hwnd, 0, mode, false) {
            restored += 1;
        }
    }

    restored
}

/// Layer 3 standalone companion watchdog (`TaskbarFlow.exe --tray-watchdog <daemon_pid> <ipc_hwnd>`).
/// Sleeps on a Windows kernel wait (0% CPU, zero GUI/COM/locks) and exits the moment hidden count hits 0.
pub fn run_watchdog_main(daemon_pid: u32, daemon_ipc_hwnd: isize) {
    if daemon_pid == 0 {
        return;
    }
    let mapping = unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, HIDDEN_MAPPING_NAME) };
    let Ok(mapping) = mapping else {
        let _ = recover_orphaned_windows_on_startup();
        return;
    };
    let size = std::mem::size_of::<SharedHiddenTable>();
    let view = unsafe { MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size) };
    if view.Value.is_null() {
        unsafe {
            let _ = CloseHandle(mapping);
        }
        let _ = recover_orphaned_windows_on_startup();
        return;
    }
    let ptr = view.Value as *mut SharedHiddenTable;

    let h_daemon = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, daemon_pid) } {
        Ok(h) => h,
        Err(_) => {
            // Daemon already dead before watchdog attached: rescue immediately!
            unsafe {
                restore_all_from_table_ptr(ptr);
                let _ = UnmapViewOfFile(view);
                let _ = CloseHandle(mapping);
            }
            return;
        }
    };

    let ev_name = watchdog_event_name(daemon_pid);
    let h_stop = unsafe {
        OpenEventW(
            windows::Win32::System::Threading::EVENT_ALL_ACCESS,
            false,
            PCWSTR(ev_name.as_ptr()),
        )
        .ok()
    };

    loop {
        let wait_res = if let Some(stop) = h_stop {
            unsafe { WaitForMultipleObjects(&[h_daemon, stop], false, WATCHDOG_POLL_MS) }
        } else {
            unsafe { WaitForMultipleObjects(&[h_daemon], false, WATCHDOG_POLL_MS) }
        };

        if wait_res == WAIT_OBJECT_0 {
            // Daemon process exited, crashed, or was forcibly terminated.
            unsafe { restore_all_from_table_ptr(ptr) };
            break;
        }
        if h_stop.is_some() && wait_res.0 == WAIT_OBJECT_0.0 + 1 {
            // Clean stop signaled: all hidden windows were restored.
            break;
        }
        if wait_res == WAIT_TIMEOUT {
            let count = unsafe { (*ptr).count.load(Ordering::Acquire) };
            let live_pid = unsafe { (*ptr).daemon_pid.load(Ordering::Acquire) };
            if count == 0 || live_pid != daemon_pid {
                break;
            }
            let hb = unsafe { (*ptr).heartbeat_tick.load(Ordering::Acquire) };
            let now = unsafe { GetTickCount64() };
            if hb != 0 && now.wrapping_sub(hb) > WATCHDOG_HANG_TIMEOUT_MS {
                let ipc_raw = if daemon_ipc_hwnd != 0 {
                    daemon_ipc_hwnd
                } else {
                    (unsafe { (*ptr).daemon_ipc_hwnd.load(Ordering::Acquire) }) as isize
                };
                let mut res: usize = 0;
                let responsive = ipc_raw != 0
                    && unsafe {
                        SendMessageTimeoutW(
                            HWND(ipc_raw as *mut c_void),
                            WM_NULL,
                            WPARAM(0),
                            LPARAM(0),
                            SMTO_ABORTIFHUNG,
                            2_000,
                            Some(&mut res),
                        )
                    }
                    .0 != 0;
                if !responsive {
                    unsafe { restore_all_from_table_ptr(ptr) };
                    break;
                }
            }
        } else {
            break;
        }
    }

    unsafe {
        if let Some(stop) = h_stop {
            let _ = CloseHandle(stop);
        }
        let _ = CloseHandle(h_daemon);
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(mapping);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_parsing_and_roundtrip() {
        assert_eq!(MinimizeToTrayMode::from_str("off"), MinimizeToTrayMode::Off);
        assert_eq!(MinimizeToTrayMode::from_str("hide"), MinimizeToTrayMode::Hide);
        assert_eq!(
            MinimizeToTrayMode::from_str("keep_alt_tab"),
            MinimizeToTrayMode::KeepAltTab
        );
        assert_eq!(
            MinimizeToTrayMode::from_str("unknown"),
            MinimizeToTrayMode::Hide
        );
        assert!(!MinimizeToTrayMode::Off.is_enabled());
        assert!(MinimizeToTrayMode::Hide.is_enabled());
        assert!(MinimizeToTrayMode::KeepAltTab.is_enabled());
        assert_eq!(MinimizeToTrayMode::Hide.as_str(), "hide");
        assert_eq!(MinimizeToTrayMode::KeepAltTab.as_str(), "keep_alt_tab");
        assert_eq!(MinimizeToTrayMode::Off.as_str(), "off");
    }

    #[test]
    fn shared_table_matches_hook_dll_abi() {
        assert_eq!(std::mem::size_of::<HiddenWindowSlot>(), 24);
        assert_eq!(
            std::mem::size_of::<SharedHiddenTable>(),
            48 + 24 * MAX_HIDDEN_WINDOWS
        );
    }

    #[test]
    fn protected_classes_are_rejected() {
        assert!(is_forbidden_class("Shell_TrayWnd"));
        assert!(is_forbidden_class("Progman"));
        assert!(is_forbidden_class("TaskbarFlowFlyout"));
        assert!(!is_forbidden_class("Notepad"));
        assert!(!is_forbidden_class("Chrome_WidgetWin_1"));
    }
}
