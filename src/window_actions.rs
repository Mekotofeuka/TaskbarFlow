//! Reliable "Always on Top" pinning (with zero-idle recovery guard) and
//! DPI-/maximized-aware multi-monitor window moving for TaskbarFlow (B10).
//!
//! Design guarantees:
//! - Zero background threads, zero `SetWinEventHook` subscriptions, and 0% CPU
//!   when disabled OR when zero windows are pinned.
//! - Verifies `WS_EX_TOPMOST` actually stuck after async `SetWindowPos` and
//!   retries up to 2 times; silently detects elevated (UIPI-blocked) windows
//!   before leaving any false pinned marker.
//! - Lightweight WinEvent guard (active ONLY while >= 1 window is pinned)
//!   re-asserts `HWND_TOPMOST` if an app/Windows drops it on minimize-restore
//!   or focus change — without PowerToys' click-blocking overlay border window.
//! - Multi-monitor move preserves maximized state, scales proportions across
//!   different resolutions/DPIs (double-apply for `WM_DPICHANGED`), and clamps
//!   strictly inside the target monitor's work area.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFOEXW,
    MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EVENT_OBJECT_DESTROY,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EnumWindows, GA_ROOT, GWL_EXSTYLE,
    GWL_STYLE, GetAncestor, GetClassNameW, GetMessageW, GetPropW, GetWindowLongPtrW,
    GetWindowPlacement, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOPMOST, IsHungAppWindow, IsIconic, IsWindow,
    IsWindowVisible, IsZoomed, KillTimer, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    RemovePropW, SW_RESTORE, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, SWP_ASYNCWINDOWPOS,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SetPropW,
    SetTimer, SetWindowPlacement, SetWindowPos, ShowWindowAsync, TranslateMessage,
    WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPLACEMENT, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_APP, WM_DESTROY, WM_TIMER, WNDCLASSW, WPF_ASYNCWINDOWPLACEMENT,
    WPF_RESTORETOMAXIMIZED, WS_CHILD, WS_EX_TOPMOST, WS_SIZEBOX,
};
use windows::core::{BOOL, HRESULT, PCSTR, PCWSTR, PWSTR};

const PIN_PROP_NAME: PCWSTR = windows::core::w!("TaskbarFlow_PinnedTopmost");
const GUARD_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_PinGuard_Msg");
const WM_GUARD_SYNC: u32 = WM_APP + 1;
const WM_GUARD_STOP: u32 = WM_APP + 2;
const TIMER_VERIFY_ID: usize = 1;
const TIMER_SAFETY_ID: usize = 2;
const VERIFY_INTERVAL_MS: u32 = 220;
const SAFETY_INTERVAL_MS: u32 = 1000;
const MAX_VERIFY_TRIES: u8 = 2;

const PROTECTED_CLASSES: &[&str] = &[
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "Progman",
    "WorkerW",
    "NotifyIconOverflowWindow",
    "TopLevelOverflowWindow",
    "Windows.UI.Core.CoreWindow",
    "ApplicationManager_DesktopShellWindow",
    "TaskListThumbnailWnd",
    "DV2ControlHost",
    "MultitaskingViewFrame",
    "ForegroundStaging",
    "TaskbarFlow_Daemon_IPC",
    "TaskbarFlow_LiquidFlyout",
    "TaskbarFlow_LiquidGlass",
    "TaskbarFlow_TrayMirror",
    "TaskbarFlow_MiniMonitor",
    "TaskbarFlow_PinGuard_Msg",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinnedWindowInfo {
    pub hwnd: isize,
    pub owner_pid: u32,
    pub title: String,
    pub exe_path: String,
    pub is_topmost_now: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PinOutcome {
    Pinned,
    Unpinned,
    ElevatedBlocked,
    InvalidWindow,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PinToggleResult {
    pub hwnd: isize,
    pub pinned: bool,
    pub outcome: PinOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorTarget {
    pub index: usize,
    pub hmonitor: isize,
    pub device_name: String,
    pub friendly_name: String,
    pub is_primary: bool,
    pub rc_monitor: [i32; 4],
    pub rc_work: [i32; 4],
    pub dpi: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveDestination {
    Next,
    MonitorIndex(usize),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveWindowResult {
    pub ok: bool,
    pub hwnd: isize,
    pub from_monitor: usize,
    pub to_monitor: usize,
    pub to_name: String,
    pub was_maximized: bool,
    pub reason: String,
}

#[derive(Debug, Clone)]
struct PinnedEntry {
    hwnd: isize,
    owner_pid: u32,
    verify_tries_left: u8,
    next_verify_ms: u64,
}

#[derive(Default)]
struct PinStore {
    entries: HashMap<isize, PinnedEntry>,
    guard_hwnd: usize,
    guard_running: bool,
}

static STORE: OnceLock<Mutex<PinStore>> = OnceLock::new();
static PINNED_COUNT: AtomicUsize = AtomicUsize::new(0);
static GUARD_CLASS_REGISTERED: AtomicBool = AtomicBool::new(false);

fn store() -> &'static Mutex<PinStore> {
    STORE.get_or_init(|| Mutex::new(PinStore::default()))
}

fn is_protected_class(cls: &str) -> bool {
    if cls.starts_with("TaskbarFlow") {
        return true;
    }
    PROTECTED_CLASSES
        .iter()
        .any(|p| p.eq_ignore_ascii_case(cls))
}

fn read_window_class(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

fn read_window_title(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize).saturating_add(1).min(512)];
    let got = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if got <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..got as usize])
}

fn read_process_exe_path(pid: u32) -> String {
    if pid == 0 {
        return String::new();
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
            .is_ok();
        let _ = CloseHandle(h);
        if ok && len > 0 {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    pid
}

/// Resolves any HWND to its actionable top-level root window, rejecting system/shell/own surfaces.
pub fn resolve_actionable_window(raw_hwnd: isize) -> Option<HWND> {
    if raw_hwnd == 0 {
        return None;
    }
    let input = HWND(raw_hwnd as *mut c_void);
    if !unsafe { IsWindow(Some(input)).as_bool() } {
        return None;
    }
    let root = unsafe { GetAncestor(input, GA_ROOT) };
    let hwnd = if !root.is_invalid() && unsafe { IsWindow(Some(root)).as_bool() } {
        root
    } else {
        input
    };
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 };
    if (style & WS_CHILD.0) != 0 {
        return None;
    }
    let cls = read_window_class(hwnd);
    if is_protected_class(&cls) {
        return None;
    }
    Some(hwnd)
}

pub fn is_window_topmost(hwnd: HWND) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }
    let ex = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 };
    (ex & WS_EX_TOPMOST.0) != 0
}

pub fn is_window_pinned_by_us(hwnd: HWND) -> bool {
    if hwnd.is_invalid() || !unsafe { IsWindow(Some(hwnd)).as_bool() } {
        return false;
    }
    let prop = unsafe { GetPropW(hwnd, PIN_PROP_NAME) };
    !prop.is_invalid() && !prop.0.is_null()
}

pub fn is_window_pinned(raw_hwnd: isize) -> bool {
    let Some(hwnd) = resolve_actionable_window(raw_hwnd) else {
        return false;
    };
    is_window_topmost(hwnd) || is_window_pinned_by_us(hwnd)
}

fn foreign_swp_flags() -> windows::Win32::UI::WindowsAndMessaging::SET_WINDOW_POS_FLAGS {
    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS
}

fn apply_topmost_raw(hwnd: HWND, enable: bool) -> bool {
    if unsafe { IsHungAppWindow(hwnd).as_bool() } {
        return false;
    }
    let insert_after = if enable { HWND_TOPMOST } else { HWND_NOTOPMOST };
    unsafe { SetWindowPos(hwnd, Some(insert_after), 0, 0, 0, 0, foreign_swp_flags()).is_ok() }
}

/// Pins a window above all others with UIPI pre-check, async retry verification, and guard startup.
pub fn pin_window(raw_hwnd: isize) -> PinToggleResult {
    let Some(hwnd) = resolve_actionable_window(raw_hwnd) else {
        return PinToggleResult {
            hwnd: raw_hwnd,
            pinned: false,
            outcome: PinOutcome::InvalidWindow,
        };
    };
    let h_raw = hwnd.0 as isize;
    // UIPI check via SetPropW: elevated windows reliably return AccessDenied before we mutate Z-order.
    let prop_res = unsafe { SetPropW(hwnd, PIN_PROP_NAME, Some(HANDLE(1usize as *mut c_void))) };
    if prop_res.is_err() {
        return PinToggleResult {
            hwnd: h_raw,
            pinned: is_window_topmost(hwnd),
            outcome: PinOutcome::ElevatedBlocked,
        };
    }

    if !apply_topmost_raw(hwnd, true) {
        let _ = unsafe { RemovePropW(hwnd, PIN_PROP_NAME) };
        return PinToggleResult {
            hwnd: h_raw,
            pinned: is_window_topmost(hwnd),
            outcome: PinOutcome::Failed,
        };
    }

    let now = unsafe { GetTickCount64() };
    let pid = window_pid(hwnd);
    {
        let Ok(mut st) = store().lock() else {
            return PinToggleResult {
                hwnd: h_raw,
                pinned: true,
                outcome: PinOutcome::Pinned,
            };
        };
        st.entries.insert(
            h_raw,
            PinnedEntry {
                hwnd: h_raw,
                owner_pid: pid,
                verify_tries_left: MAX_VERIFY_TRIES,
                next_verify_ms: now.saturating_add(VERIFY_INTERVAL_MS as u64),
            },
        );
        PINNED_COUNT.store(st.entries.len(), Ordering::Release);
        ensure_guard_running_locked(&mut st);
    }

    PinToggleResult {
        hwnd: h_raw,
        pinned: true,
        outcome: PinOutcome::Pinned,
    }
}

/// Unpins a window (whether pinned by TaskbarFlow or already topmost) and stops guard if none left.
pub fn unpin_window(raw_hwnd: isize) -> PinToggleResult {
    let Some(hwnd) = resolve_actionable_window(raw_hwnd) else {
        return PinToggleResult {
            hwnd: raw_hwnd,
            pinned: false,
            outcome: PinOutcome::InvalidWindow,
        };
    };
    let h_raw = hwnd.0 as isize;
    let had_prop = is_window_pinned_by_us(hwnd);
    let _ = unsafe { RemovePropW(hwnd, PIN_PROP_NAME) };

    if !apply_topmost_raw(hwnd, false) {
        if had_prop {
            let _ = unsafe { SetPropW(hwnd, PIN_PROP_NAME, Some(HANDLE(1usize as *mut c_void))) };
        }
        return PinToggleResult {
            hwnd: h_raw,
            pinned: is_window_topmost(hwnd),
            outcome: PinOutcome::ElevatedBlocked,
        };
    }

    {
        if let Ok(mut st) = store().lock() {
            st.entries.remove(&h_raw);
            PINNED_COUNT.store(st.entries.len(), Ordering::Release);
            if st.entries.is_empty() {
                stop_guard_locked(&mut st);
            }
        }
    }

    // One-shot async verify: some apps need a second HWND_NOTOPMOST pass 100ms later.
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        let h = HWND(h_raw as *mut c_void);
        if unsafe { IsWindow(Some(h)).as_bool() }
            && !is_window_pinned_by_us(h)
            && is_window_topmost(h)
        {
            let _ = apply_topmost_raw(h, false);
        }
    });

    PinToggleResult {
        hwnd: h_raw,
        pinned: false,
        outcome: PinOutcome::Unpinned,
    }
}

pub fn toggle_pin_window(raw_hwnd: isize) -> PinToggleResult {
    if is_window_pinned(raw_hwnd) {
        unpin_window(raw_hwnd)
    } else {
        pin_window(raw_hwnd)
    }
}

/// Unpins ONLY windows marked by TaskbarFlow (never touches third-party topmost apps like Task Manager).
pub fn unpin_all_owned() -> usize {
    let hwnds: Vec<isize> = {
        let Ok(mut st) = store().lock() else {
            return 0;
        };
        let list: Vec<isize> = st.entries.keys().copied().collect();
        st.entries.clear();
        PINNED_COUNT.store(0, Ordering::Release);
        stop_guard_locked(&mut st);
        list
    };

    let mut count = 0usize;
    for raw in hwnds {
        let hwnd = HWND(raw as *mut c_void);
        if unsafe { IsWindow(Some(hwnd)).as_bool() } {
            let _ = unsafe { RemovePropW(hwnd, PIN_PROP_NAME) };
            let _ = apply_topmost_raw(hwnd, false);
            count += 1;
        }
    }
    count
}

fn enumerate_prop_marked_windows() -> Vec<(isize, u32)> {
    let mut found: Vec<(isize, u32)> = Vec::new();
    unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        if unsafe { IsWindow(Some(hwnd)).as_bool() } && is_window_pinned_by_us(hwnd) {
            let vec = unsafe { &mut *(lparam.0 as *mut Vec<(isize, u32)>) };
            vec.push((hwnd.0 as isize, window_pid(hwnd)));
        }
        BOOL(1)
    }
    unsafe {
        let _ = EnumWindows(
            Some(enum_cb),
            LPARAM((&mut found as *mut Vec<(isize, u32)>) as isize),
        );
    }
    found
}

/// On daemon startup, adopts any windows that still carry our `TaskbarFlow_PinnedTopmost` prop
/// (e.g. after an unexpected crash/restart). Spawns zero threads when none exist.
pub fn adopt_existing_pinned_windows() -> usize {
    let found: Vec<(isize, u32)> = enumerate_prop_marked_windows()
        .into_iter()
        .filter(|(raw, _)| unsafe { IsWindowVisible(HWND(*raw as *mut c_void)).as_bool() })
        .collect();
    if found.is_empty() {
        return 0;
    }
    let now = unsafe { GetTickCount64() };
    let Ok(mut st) = store().lock() else {
        return 0;
    };
    for (h_raw, pid) in &found {
        st.entries.entry(*h_raw).or_insert(PinnedEntry {
            hwnd: *h_raw,
            owner_pid: *pid,
            verify_tries_left: 1,
            next_verify_ms: now.saturating_add(150),
        });
    }
    PINNED_COUNT.store(st.entries.len(), Ordering::Release);
    if !st.entries.is_empty() {
        ensure_guard_running_locked(&mut st);
    }
    found.len()
}

/// Lists windows currently pinned by TaskbarFlow (works from both daemon and CLI processes).
pub fn list_pinned_windows() -> Vec<PinnedWindowInfo> {
    let snapshot: Vec<(isize, u32)> = if PINNED_COUNT.load(Ordering::Relaxed) == 0 {
        enumerate_prop_marked_windows()
    } else {
        prune_and_verify_pinned(false);
        let Ok(st) = store().lock() else {
            return Vec::new();
        };
        st.entries
            .values()
            .map(|e| (e.hwnd, e.owner_pid))
            .collect()
    };
    let mut out = Vec::with_capacity(snapshot.len());
    for (raw, pid) in snapshot {
        let hwnd = HWND(raw as *mut c_void);
        if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
            continue;
        }
        out.push(PinnedWindowInfo {
            hwnd: raw,
            owner_pid: pid,
            title: read_window_title(hwnd),
            exe_path: read_process_exe_path(pid),
            is_topmost_now: is_window_topmost(hwnd),
        });
    }
    out
}

/// Called from the heartbeat tick and guard WinEvents; zero syscalls when 0 windows are pinned.
pub fn pulse_maintenance() {
    if PINNED_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    prune_and_verify_pinned(true);
}

fn prune_and_verify_pinned(reassert_lost: bool) -> bool {
    let now = unsafe { GetTickCount64() };
    let mut to_remove: Vec<isize> = Vec::new();
    let mut to_reassert: Vec<isize> = Vec::new();
    let mut needs_verify_timer = false;

    {
        let Ok(mut st) = store().lock() else {
            return false;
        };
        for (&raw, entry) in st.entries.iter_mut() {
            let hwnd = HWND(raw as *mut c_void);
            if !unsafe { IsWindow(Some(hwnd)).as_bool() } {
                to_remove.push(raw);
                continue;
            }
            if entry.owner_pid != 0 && window_pid(hwnd) != entry.owner_pid {
                to_remove.push(raw);
                continue;
            }
            // If window was explicitly hidden to tray, keep marker until restored, don't fight visibility.
            let iconic = unsafe { IsIconic(hwnd).as_bool() };
            let visible = unsafe { IsWindowVisible(hwnd).as_bool() };
            if !visible && !iconic {
                continue;
            }
            let topmost = is_window_topmost(hwnd);
            if topmost {
                entry.verify_tries_left = 0;
            } else if !iconic {
                if entry.verify_tries_left > 0 {
                    if now >= entry.next_verify_ms {
                        to_reassert.push(raw);
                        entry.verify_tries_left -= 1;
                        entry.next_verify_ms = now.saturating_add(420);
                    }
                    if entry.verify_tries_left > 0 {
                        needs_verify_timer = true;
                    }
                } else if reassert_lost {
                    to_reassert.push(raw);
                }
            } else if entry.verify_tries_left > 0 {
                needs_verify_timer = true;
            }
        }
        for raw in to_remove {
            st.entries.remove(&raw);
        }
        PINNED_COUNT.store(st.entries.len(), Ordering::Release);
        if st.entries.is_empty() {
            stop_guard_locked(&mut st);
            return false;
        }
    }

    for raw in to_reassert {
        let hwnd = HWND(raw as *mut c_void);
        if unsafe { IsWindow(Some(hwnd)).as_bool() }
            && is_window_pinned_by_us(hwnd)
            && !unsafe { IsIconic(hwnd).as_bool() }
        {
            let _ = apply_topmost_raw(hwnd, true);
        }
    }
    needs_verify_timer
}

fn ensure_guard_running_locked(st: &mut PinStore) {
    if st.guard_running {
        if st.guard_hwnd != 0 {
            let _ = unsafe {
                PostMessageW(
                    Some(HWND(st.guard_hwnd as *mut c_void)),
                    WM_GUARD_SYNC,
                    WPARAM(0),
                    LPARAM(0),
                )
            };
        }
        return;
    }
    st.guard_running = true;
    let _ = std::thread::Builder::new()
        .name("tf-pin-guard".into())
        .spawn(run_guard_thread);
}

fn stop_guard_locked(st: &mut PinStore) {
    st.guard_running = false;
    let hwnd = st.guard_hwnd;
    st.guard_hwnd = 0;
    if hwnd != 0 {
        let _ = unsafe {
            PostMessageW(
                Some(HWND(hwnd as *mut c_void)),
                WM_GUARD_STOP,
                WPARAM(0),
                LPARAM(0),
            )
        };
    }
}

fn run_guard_thread() {
    unsafe {
        if !GUARD_CLASS_REGISTERED.swap(true, Ordering::AcqRel) {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(guard_wnd_proc),
                lpszClassName: GUARD_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
        }

        let Ok(hwnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            GUARD_CLASS,
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            None,
            None,
            None,
            None,
        ) else {
            if let Ok(mut st) = store().lock() {
                st.guard_running = false;
            }
            return;
        };

        {
            if let Ok(mut st) = store().lock() {
                if st.entries.is_empty() || !st.guard_running {
                    let _ = DestroyWindow(hwnd);
                    st.guard_running = false;
                    return;
                }
                st.guard_hwnd = hwnd.0 as usize;
            }
        }

        let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
        let hooks: [HWINEVENTHOOK; 3] = [
            SetWinEventHook(
                EVENT_SYSTEM_MINIMIZEEND,
                EVENT_SYSTEM_MINIMIZEEND,
                None,
                Some(guard_win_event_proc),
                0,
                0,
                flags,
            ),
            SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND,
                EVENT_SYSTEM_FOREGROUND,
                None,
                Some(guard_win_event_proc),
                0,
                0,
                flags,
            ),
            SetWinEventHook(
                EVENT_OBJECT_DESTROY,
                EVENT_OBJECT_DESTROY,
                None,
                Some(guard_win_event_proc),
                0,
                0,
                flags,
            ),
        ];

        let _ = SetTimer(Some(hwnd), TIMER_VERIFY_ID, VERIFY_INTERVAL_MS, None);
        let _ = SetTimer(Some(hwnd), TIMER_SAFETY_ID, SAFETY_INTERVAL_MS, None);

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = KillTimer(Some(hwnd), TIMER_VERIFY_ID);
        let _ = KillTimer(Some(hwnd), TIMER_SAFETY_ID);
        for h in hooks {
            if !h.is_invalid() {
                let _ = UnhookWinEvent(h);
            }
        }
        let _ = DestroyWindow(hwnd);
        if let Ok(mut st) = store().lock() {
            if st.guard_hwnd == hwnd.0 as usize {
                st.guard_hwnd = 0;
            }
            st.guard_running = false;
        }
    }
}

unsafe extern "system" fn guard_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if PINNED_COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    if event == EVENT_OBJECT_DESTROY && (id_object != 0 || id_child != 0) {
        return;
    }
    if event == EVENT_SYSTEM_MINIMIZEEND && !hwnd.is_invalid() {
        let raw = hwnd.0 as isize;
        let guard_to_sync = store().lock().ok().and_then(|mut st| {
            let entry = st.entries.get_mut(&raw)?;
            entry.verify_tries_left = entry.verify_tries_left.max(1);
            entry.next_verify_ms = unsafe { GetTickCount64() }.saturating_add(VERIFY_INTERVAL_MS as u64);
            Some(st.guard_hwnd)
        });
        if let Some(gh) = guard_to_sync {
            if !is_window_topmost(hwnd) {
                let _ = apply_topmost_raw(hwnd, true);
            }
            if gh != 0 {
                let _ = unsafe {
                    PostMessageW(
                        Some(HWND(gh as *mut c_void)),
                        WM_GUARD_SYNC,
                        WPARAM(0),
                        LPARAM(0),
                    )
                };
            }
        }
        return;
    }
    let _ = prune_and_verify_pinned(true);
}

unsafe extern "system" fn guard_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_GUARD_SYNC => {
            unsafe {
                let _ = SetTimer(Some(hwnd), TIMER_VERIFY_ID, VERIFY_INTERVAL_MS, None);
            }
            LRESULT(0)
        }
        WM_GUARD_STOP => {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER_VERIFY_ID);
                let _ = KillTimer(Some(hwnd), TIMER_SAFETY_ID);
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_VERIFY_ID => {
            let keep_timer = prune_and_verify_pinned(true);
            if !keep_timer {
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_VERIFY_ID);
                }
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_SAFETY_ID => {
            let _ = prune_and_verify_pinned(true);
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ---------------------------------------------------------------------------
// Multi-monitor enumeration & DPI-/maximized-aware window moving
// ---------------------------------------------------------------------------

type GetDpiForMonitorFn = unsafe extern "system" fn(HMONITOR, u32, *mut u32, *mut u32) -> HRESULT;

static GET_DPI_FN: OnceLock<Option<GetDpiForMonitorFn>> = OnceLock::new();

fn monitor_effective_dpi(hmon: HMONITOR) -> u32 {
    let f = *GET_DPI_FN.get_or_init(|| unsafe {
        let name = windows::core::w!("shcore.dll");
        let hmod = GetModuleHandleW(name).or_else(|_| LoadLibraryW(name)).ok()?;
        let proc = GetProcAddress(hmod, PCSTR(c"GetDpiForMonitor".as_ptr().cast()))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            GetDpiForMonitorFn,
        >(proc))
    });
    if let Some(func) = f {
        let mut dx = 96u32;
        let mut dy = 96u32;
        if unsafe { func(hmon, 0, &mut dx, &mut dy) }.is_ok() && dx >= 48 {
            return dx;
        }
    }
    96
}

/// Enumerates connected monitors in stable human order: primary = #1, then left-to-right, top-to-bottom.
pub fn list_monitors() -> Vec<MonitorTarget> {
    struct RawMon {
        hmonitor: isize,
        device_name: String,
        is_primary: bool,
        rc_monitor: [i32; 4],
        rc_work: [i32; 4],
        dpi: u32,
    }
    let mut raw: Vec<RawMon> = Vec::new();
    unsafe extern "system" fn mon_cb(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<RawMon>) };
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut mi.monitorInfo as *mut _).as_bool() } {
            let end = mi
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mi.szDevice.len());
            let device_name = String::from_utf16_lossy(&mi.szDevice[..end]);
            let rm = mi.monitorInfo.rcMonitor;
            let rw = mi.monitorInfo.rcWork;
            list.push(RawMon {
                hmonitor: hmon.0 as isize,
                device_name,
                is_primary: (mi.monitorInfo.dwFlags & 1) != 0,
                rc_monitor: [rm.left, rm.top, rm.right, rm.bottom],
                rc_work: [rw.left, rw.top, rw.right, rw.bottom],
                dpi: monitor_effective_dpi(hmon),
            });
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(mon_cb),
            LPARAM((&mut raw as *mut Vec<RawMon>) as isize),
        );
    }

    raw.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.rc_monitor[0].cmp(&b.rc_monitor[0]))
            .then_with(|| a.rc_monitor[1].cmp(&b.rc_monitor[1]))
    });

    // Attach friendly monitor names from display_mgr if available (fast GDI/CCD query).
    let friendly_map: HashMap<String, String> = crate::display_mgr::query_displays()
        .displays
        .into_iter()
        .filter(|d| !d.friendly_name.is_empty())
        .map(|d| (d.device_name, d.friendly_name))
        .collect();

    raw.into_iter()
        .enumerate()
        .map(|(idx, m)| {
            let friendly = friendly_map
                .get(&m.device_name)
                .cloned()
                .unwrap_or_default();
            MonitorTarget {
                index: idx + 1,
                hmonitor: m.hmonitor,
                device_name: m.device_name,
                friendly_name: friendly,
                is_primary: m.is_primary,
                rc_monitor: m.rc_monitor,
                rc_work: m.rc_work,
                dpi: m.dpi,
            }
        })
        .collect()
}

pub fn monitor_count() -> usize {
    list_monitors().len()
}

pub fn window_monitor_index(raw_hwnd: isize, monitors: &[MonitorTarget]) -> Option<usize> {
    let hwnd = resolve_actionable_window(raw_hwnd)?;
    let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let h_raw = hmon.0 as isize;
    monitors
        .iter()
        .find(|m| m.hmonitor == h_raw)
        .map(|m| m.index)
}

/// Computes the target window rectangle on `dst_work` from `src_rect` on `src_work`,
/// scaling size across DPI differences (for resizable windows) and clamping strictly inside `dst_work`.
pub fn compute_moved_window_rect(
    src_rect: [i32; 4],
    src_work: [i32; 4],
    dst_work: [i32; 4],
    src_dpi: u32,
    dst_dpi: u32,
    resizable: bool,
) -> [i32; 4] {
    let src_w = (src_rect[2] - src_rect[0]).max(120);
    let src_h = (src_rect[3] - src_rect[1]).max(80);
    let sw_w = (src_work[2] - src_work[0]).max(1);
    let sw_h = (src_work[3] - src_work[1]).max(1);
    let dw_w = (dst_work[2] - dst_work[0]).max(120);
    let dw_h = (dst_work[3] - dst_work[1]).max(80);

    let dpi_ratio = if src_dpi >= 48 && dst_dpi >= 48 {
        dst_dpi as f64 / src_dpi as f64
    } else {
        1.0
    };

    let (new_w, new_h) = if resizable {
        let scaled_w = (src_w as f64 * dpi_ratio).round() as i32;
        let scaled_h = (src_h as f64 * dpi_ratio).round() as i32;
        (scaled_w.clamp(160, dw_w), scaled_h.clamp(120, dw_h))
    } else {
        (src_w.min(dw_w), src_h.min(dw_h))
    };

    // Preserve proportional offset within the source work area, clamped into destination work area.
    let rel_x = ((src_rect[0] - src_work[0]) as f64 / sw_w as f64).clamp(0.0, 1.0);
    let rel_y = ((src_rect[1] - src_work[1]) as f64 / sw_h as f64).clamp(0.0, 1.0);

    let max_left = dst_work[2] - new_w;
    let max_top = dst_work[3] - new_h;
    let raw_left = dst_work[0] + (rel_x * dw_w as f64).round() as i32;
    let raw_top = dst_work[1] + (rel_y * dw_h as f64).round() as i32;
    let left = raw_left.clamp(dst_work[0], max_left.max(dst_work[0]));
    let top = raw_top.clamp(dst_work[1], max_top.max(dst_work[1]));

    [left, top, left + new_w, top + new_h]
}

fn read_dwm_insets(hwnd: HWND, win_rect: RECT) -> [i32; 4] {
    let mut frame = RECT::default();
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut frame as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
    };
    if !ok || frame.right <= frame.left || frame.bottom <= frame.top {
        return [0, 0, 0, 0];
    }
    [
        (frame.left - win_rect.left).clamp(0, 24),
        (frame.top - win_rect.top).clamp(0, 24),
        (win_rect.right - frame.right).clamp(0, 24),
        (win_rect.bottom - frame.bottom).clamp(0, 24),
    ]
}

/// Moves a window cleanly to another monitor, preserving maximized state, handling minimized
/// windows, and compensating for different resolutions and DPI scaling.
pub fn move_window_to_monitor(raw_hwnd: isize, dest: MoveDestination) -> MoveWindowResult {
    let fail = |reason: &str| MoveWindowResult {
        ok: false,
        hwnd: raw_hwnd,
        from_monitor: 0,
        to_monitor: 0,
        to_name: String::new(),
        was_maximized: false,
        reason: reason.to_string(),
    };

    let Some(hwnd) = resolve_actionable_window(raw_hwnd) else {
        return fail("invalid_window");
    };
    let h_raw = hwnd.0 as isize;
    if unsafe { IsHungAppWindow(hwnd).as_bool() } {
        return fail("window_hung");
    }

    let monitors = list_monitors();
    if monitors.len() < 2 {
        return fail("single_monitor");
    }

    let cur_hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) }.0 as isize;
    let src_pos = monitors
        .iter()
        .position(|m| m.hmonitor == cur_hmon)
        .unwrap_or(0);
    let src_mon = &monitors[src_pos];

    let dst_pos = match dest {
        MoveDestination::Next => (src_pos + 1) % monitors.len(),
        MoveDestination::MonitorIndex(idx) => {
            if let Some(p) = monitors.iter().position(|m| m.index == idx) {
                p
            } else {
                return fail("monitor_not_found");
            }
        }
    };
    if dst_pos == src_pos {
        return MoveWindowResult {
            ok: true,
            hwnd: h_raw,
            from_monitor: src_mon.index,
            to_monitor: src_mon.index,
            to_name: src_mon.friendly_name.clone(),
            was_maximized: unsafe { IsZoomed(hwnd).as_bool() },
            reason: "already_on_monitor".to_string(),
        };
    }
    let dst_mon = &monitors[dst_pos];

    let mut wp = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    let has_wp = unsafe { GetWindowPlacement(hwnd, &mut wp).is_ok() };
    let was_minimized = unsafe { IsIconic(hwnd).as_bool() }
        || (has_wp && wp.showCmd == SW_SHOWMINIMIZED.0 as u32);
    let was_maximized = unsafe { IsZoomed(hwnd).as_bool() }
        || (has_wp && wp.showCmd == SW_SHOWMAXIMIZED.0 as u32)
        || (was_minimized && has_wp && (wp.flags.0 & WPF_RESTORETOMAXIMIZED.0) != 0);
    let was_topmost = is_window_topmost(hwnd);
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_STYLE) as u32 };
    let resizable = (style & WS_SIZEBOX.0) != 0;

    // Determine source normal rectangle in screen coordinates.
    let mut win_rect = RECT::default();
    let _ = unsafe { GetWindowRect(hwnd, &mut win_rect) };
    let insets = if !was_minimized && !was_maximized {
        read_dwm_insets(hwnd, win_rect)
    } else {
        [0, 0, 0, 0]
    };
    let src_rect_screen = if (was_maximized || was_minimized) && has_wp {
        // rcNormalPosition is in workspace coords relative to its monitor's rcWork origin.
        let ox = src_mon.rc_work[0] - src_mon.rc_monitor[0];
        let oy = src_mon.rc_work[1] - src_mon.rc_monitor[1];
        [
            wp.rcNormalPosition.left + ox,
            wp.rcNormalPosition.top + oy,
            wp.rcNormalPosition.right + ox,
            wp.rcNormalPosition.bottom + oy,
        ]
    } else {
        [
            win_rect.left + insets[0],
            win_rect.top + insets[1],
            win_rect.right - insets[2],
            win_rect.bottom - insets[3],
        ]
    };

    let dst_visible = compute_moved_window_rect(
        src_rect_screen,
        src_mon.rc_work,
        dst_mon.rc_work,
        src_mon.dpi,
        dst_mon.dpi,
        resizable,
    );
    // Re-expand by DWM invisible border insets so the visible frame aligns cleanly.
    let dst_raw = [
        dst_visible[0] - insets[0],
        dst_visible[1] - insets[1],
        dst_visible[2] + insets[2],
        dst_visible[3] + insets[3],
    ];

    let dst_ox = dst_mon.rc_work[0] - dst_mon.rc_monitor[0];
    let dst_oy = dst_mon.rc_work[1] - dst_mon.rc_monitor[1];
    let dst_work_coords = RECT {
        left: dst_raw[0] - dst_ox,
        top: dst_raw[1] - dst_oy,
        right: dst_raw[2] - dst_ox,
        bottom: dst_raw[3] - dst_oy,
    };

    let z_flag = if was_topmost {
        SWP_NOACTIVATE | SWP_NOOWNERZORDER
    } else {
        SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER
    };
    let z_after = was_topmost.then_some(HWND_TOPMOST);

    let applied = if was_maximized || was_minimized {
        // FancyZones proven sequence: unmaximize/restore onto destination monitor first,
        // wait briefly for WM_DPICHANGED, re-apply normal rect, then re-maximize on new monitor.
        let mut step1 = wp;
        step1.length = std::mem::size_of::<WINDOWPLACEMENT>() as u32;
        step1.flags = WPF_ASYNCWINDOWPLACEMENT;
        step1.showCmd = SW_RESTORE.0 as u32;
        step1.rcNormalPosition = dst_work_coords;
        let ok1 = unsafe { SetWindowPlacement(hwnd, &step1).is_ok() };
        if ok1 {
            std::thread::sleep(Duration::from_millis(45));
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    z_after,
                    dst_raw[0],
                    dst_raw[1],
                    dst_raw[2] - dst_raw[0],
                    dst_raw[3] - dst_raw[1],
                    z_flag,
                )
            };
            if was_maximized {
                std::thread::sleep(Duration::from_millis(25));
                let _ = unsafe { ShowWindowAsync(hwnd, SW_SHOWMAXIMIZED) };
            }
            if was_topmost {
                let _ = apply_topmost_raw(hwnd, true);
            }
        }
        ok1
    } else {
        let ok1 = unsafe {
            SetWindowPos(
                hwnd,
                z_after,
                dst_raw[0],
                dst_raw[1],
                dst_raw[2] - dst_raw[0],
                dst_raw[3] - dst_raw[1],
                z_flag,
            )
            .is_ok()
        };
        if ok1 && src_mon.dpi != dst_mon.dpi {
            // Second pass after WM_DPICHANGED settles on target monitor (FancyZones #365).
            std::thread::sleep(Duration::from_millis(40));
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    z_after,
                    dst_raw[0],
                    dst_raw[1],
                    dst_raw[2] - dst_raw[0],
                    dst_raw[3] - dst_raw[1],
                    z_flag,
                )
            };
        }
        ok1
    };

    if !applied {
        return fail("access_denied_or_failed");
    }

    MoveWindowResult {
        ok: true,
        hwnd: h_raw,
        from_monitor: src_mon.index,
        to_monitor: dst_mon.index,
        to_name: if dst_mon.friendly_name.is_empty() {
            dst_mon.device_name.clone()
        } else {
            dst_mon.friendly_name.clone()
        },
        was_maximized,
        reason: "moved".to_string(),
    }
}

/// Non-blocking wrapper for UI menu/preview button clicks (keeps flyout thread snappy).
pub fn move_window_to_monitor_async(raw_hwnd: isize, dest: MoveDestination) {
    let _ = std::thread::Builder::new()
        .name("tf-move-mon".into())
        .spawn(move || {
            let _ = move_window_to_monitor(raw_hwnd, dest);
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_classes_are_rejected_from_window_actions() {
        assert!(is_protected_class("Shell_TrayWnd"));
        assert!(is_protected_class("Progman"));
        assert!(is_protected_class("TaskbarFlow_LiquidFlyout"));
        assert!(!is_protected_class("Notepad"));
        assert!(!is_protected_class("Chrome_WidgetWin_1"));
    }

    #[test]
    fn move_rect_preserves_proportions_and_clamps_across_different_dpi_and_sizes() {
        // 4K 150% (3840x2100 work) -> 1080p 100% (1920x1040 work)
        let src_work = [0, 0, 3840, 2100];
        let dst_work = [3840, 0, 5760, 1040];
        let src_rect = [384, 210, 384 + 1800, 210 + 1200]; // 10% offset, 1800x1200
        let moved = compute_moved_window_rect(src_rect, src_work, dst_work, 144, 96, true);
        // Scaled by 96/144 = 2/3 -> 1200x800, clamped strictly inside dst_work
        assert_eq!(moved[2] - moved[0], 1200);
        assert_eq!(moved[3] - moved[1], 800);
        assert!(moved[0] >= dst_work[0] && moved[2] <= dst_work[2]);
        assert!(moved[1] >= dst_work[1] && moved[3] <= dst_work[3]);
    }

    #[test]
    fn move_rect_never_exceeds_smaller_portrait_monitor_and_keeps_nonresizable_size() {
        let src_work = [0, 0, 1920, 1040];
        let dst_work = [1920, 0, 1920 + 1080, 1880]; // vertical 2nd screen
        let big_win = [100, 50, 100 + 1600, 50 + 900];
        let moved = compute_moved_window_rect(big_win, src_work, dst_work, 96, 96, true);
        assert_eq!(moved[2] - moved[0], 1080); // clamped to portrait width
        assert_eq!(moved[0], 1920);

        let fixed_dialog = [1400, 700, 1400 + 420, 700 + 300];
        let moved_fixed = compute_moved_window_rect(fixed_dialog, src_work, dst_work, 96, 144, false);
        assert_eq!(moved_fixed[2] - moved_fixed[0], 420);
        assert_eq!(moved_fixed[3] - moved_fixed[1], 300);
        assert!(moved_fixed[2] <= dst_work[2]);
        assert!(moved_fixed[3] <= dst_work[3]);
    }
}
