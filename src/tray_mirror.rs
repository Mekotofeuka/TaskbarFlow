//! Native 1-to-1 clickable mirror of the primary system tray (`TrayNotifyWnd`) onto secondary
//! Windows 10 monitors (`Shell_SecondaryTrayWnd`). Runs a dedicated lightweight Win32 message loop
//! that sleeps on `GetMessageW` (0% CPU) when disabled.
//!
//! Click routing never warps the user's cursor (`SetCursorPos` / `SendInput` are never called):
//! - Toolbar icons (`ToolbarWindow32`) are resolved via `TB_GETBUTTON` + `TRAYDATA` and dispatched
//!   directly with right-monitor screen coordinates (`NOTIFYICON_VERSION_4`) or cursor-local v0/v3
//!   callbacks, plus UI Automation `InvokePattern` for Windows 10 XAML flyouts (Volume, Network).
//! - Chevron (`^`), Clock, Show Desktop, and Input Indicator dispatch directly to their Win32
//!   controls without moving the mouse.
//! - Any system flyout or popup menu spawned on the primary monitor (`NotifyIconOverflowWindow`,
//!   `Windows.UI.Core.CoreWindow`, `#32768`, `Xaml_WindowedPopupClass`) is relocated to the clicked
//!   secondary monitor right above the mirrored tray.

use crate::display_mgr::tray_bgra_to_premul_overlay_into;
use crate::win32_api;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
    GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromPoint, ReleaseDC, SelectObject,
};
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, CoCreateInstance,
    CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAllocEx, VirtualFreeEx,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_VM_OPERATION, PROCESS_VM_READ,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    AccessibleObjectFromWindow, CUIAutomation, HWINEVENTHOOK, IAccessible, IUIAutomation,
    IUIAutomationInvokePattern, SetWinEventHook, TreeScope_Descendants, UIA_InvokePatternId,
    UnhookWinEvent,
};
use windows::Win32::UI::Controls::{
    TB_BUTTONCOUNT, TB_GETBUTTON, TB_GETITEMRECT, TBSTATE_HIDDEN, WM_MOUSELEAVE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, BM_CLICK, CS_DBLCLKS, CreateWindowExW, DefWindowProcW,
    DestroyWindow, DispatchMessageW, EVENT_OBJECT_CLOAKED, EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_SHOW, EnumChildWindows, FindWindowExW, FindWindowW, GW_HWNDNEXT,
    GWL_EXSTYLE, GWLP_USERDATA, GetMessagePos, GetMessageW, GetTopWindow, GetWindow,
    GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, HWND_TOPMOST, IDC_ARROW, IsIconic,
    IsWindowVisible, KillTimer, LoadCursorW, MA_ACTIVATE, MA_NOACTIVATE, MSG, OBJID_CLIENT,
    PW_RENDERFULLCONTENT, PostMessageW, PostQuitMessage, RegisterClassW, SC_MINIMIZE, SW_HIDE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageW, SetCursor,
    SetForegroundWindow, SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, TranslateMessage,
    ULW_ALPHA, UpdateLayeredWindow, WINEVENT_OUTOFCONTEXT, WM_ACTIVATE, WM_APP, WM_CANCELMODE,
    WM_CLOSE, WM_CONTEXTMENU,
    WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SETCURSOR, WM_SYSCOMMAND, WM_TIMER, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{BOOL, Interface, PCWSTR};

const MIRROR_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_TrayMirror");
const CMD_CLASS: PCWSTR = windows::core::w!("TaskbarFlow_TrayMirrorCmd");
const WM_SYNC_TARGETS: u32 = WM_APP + 1;
const WM_FORCE_REDRAW: u32 = WM_APP + 2;
const WM_STOP_THREAD: u32 = WM_APP + 3;
const WM_HOVER_REDRAW: u32 = WM_APP + 5;
const WM_TRAY_CHANGED: u32 = WM_APP + 6;
const WM_CHECK_VISIBILITY: u32 = WM_APP + 7;
const WM_ARM_POPUP_WATCH: u32 = WM_APP + 8;
const TIMER_REFRESH_ID: usize = 1;
const TIMER_FAST_MS: u32 = 400;
const TIMER_OCCLUDED_MS: u32 = 350;
const TIMER_IDLE_MS: u32 = 2000;
const FAST_BURST_WINDOW: Duration = Duration::from_millis(2500);
/// Idle redraw threshold, slightly under one idle tick so timer jitter never skips a cycle.
const IDLE_REDRAW_AFTER: Duration = Duration::from_millis(TIMER_IDLE_MS as u64 - 100);
/// A tracked popup that hid this recently before a mouse-down was light-dismissed BY that click.
const RECENT_DISMISS_WINDOW: Duration = Duration::from_millis(300);
/// How long a flyout gets to light-dismiss after focus transfer before a fallback nudge.
const DISMISS_GRACE: Duration = Duration::from_millis(40);
/// Upper bound for waiting on popup A to close before opening popup B (cross-dismiss).
const CROSS_DISMISS_WAIT: Duration = Duration::from_millis(80);

const NIN_SELECT: u32 = 0x0400;
const MK_LBUTTON_WP: usize = 0x0001;
const MK_RBUTTON_WP: usize = 0x0002;

static REGISTER_ONCE: Once = Once::new();

#[derive(Debug, Clone, PartialEq)]
pub struct MirrorTarget {
    pub tray_id: u64,
    pub dst_rect: RECT,
    pub src_notify_hwnd: u64,
    pub src_rect: RECT,
    pub occluded: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClickKind {
    Left,
    Right,
    Middle,
    LeftDouble,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum SlotKey {
    Chevron,
    Clock,
    InputIndicator,
    ShowDesktop,
    ToolbarIcon { owner_hwnd: u64, uid: u32 },
    Other { x_bucket: i32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ActivePopup {
    slot: SlotKey,
    popup_hwnd: u64,
    popup_cls: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ClickDecision {
    CloseOnly(Vec<(u64, String)>),
    DismissThenOpen(Vec<(u64, String)>),
    OpenOnly,
}

struct SharedMirrorState {
    targets: Mutex<Vec<MirrorTarget>>,
    cmd_hwnd: AtomicIsize,
    active_popup: Mutex<Option<ActivePopup>>,
    /// `(popup_hwnd, when)` of the last hide/cloak/destroy of the tracked active popup.
    popup_hidden: Mutex<Option<(u64, Instant)>>,
}

pub struct TrayMirrorHandle {
    shared: Arc<SharedMirrorState>,
    last_targets: Vec<MirrorTarget>,
    join: Option<JoinHandle<()>>,
}

static LIVE_MIRROR_TARGETS: std::sync::OnceLock<Mutex<Vec<MirrorTarget>>> =
    std::sync::OnceLock::new();
static LIVE_MIRROR_CMD_HWND: AtomicIsize = AtomicIsize::new(0);

/// Requests a non-blocking visibility & Z-order re-check on the mirror thread
/// (e.g. after a Liquid Flyout or Preview window opens above the taskbar).
pub fn notify_zorder_check() {
    let raw = LIVE_MIRROR_CMD_HWND.load(Ordering::Acquire);
    if raw != 0 {
        // SAFETY: Valid hidden command window owned by our mirror thread.
        unsafe {
            let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_CHECK_VISIBILITY, WPARAM(0), LPARAM(0));
        }
    }
}

/// Returns all currently active (non-occluded) secondary tray mirror rectangles on screen.
pub fn current_mirror_rects() -> Vec<RECT> {
    LIVE_MIRROR_TARGETS
        .get()
        .and_then(|m| m.lock().ok())
        .map(|v| {
            v.iter()
                .filter(|t| !t.occluded)
                .map(|t| t.dst_rect)
                .collect()
        })
        .unwrap_or_default()
}

/// Returns `(src_rect, dst_rect)` mappings for all active (non-occluded) secondary tray mirrors.
pub fn current_mirror_mappings() -> Vec<(RECT, RECT)> {
    LIVE_MIRROR_TARGETS
        .get()
        .and_then(|m| m.lock().ok())
        .map(|v| {
            v.iter()
                .filter(|t| !t.occluded)
                .map(|t| (t.src_rect, t.dst_rect))
                .collect()
        })
        .unwrap_or_default()
}

/// If screen point `(sx, sy)` is inside an active secondary tray mirror, maps it to
/// `(primary_src_x, primary_src_y, mirror_dst_rect)`.
pub fn map_mirror_point_to_primary_tray(sx: i32, sy: i32) -> Option<(i32, i32, RECT)> {
    let guard = LIVE_MIRROR_TARGETS.get()?.lock().ok()?;
    for t in guard.iter() {
        if t.occluded {
            continue;
        }
        let d = t.dst_rect;
        if sx >= d.left && sx < d.right && sy >= d.top && sy < d.bottom {
            let src_w = (t.src_rect.right - t.src_rect.left).max(1);
            let src_h = (t.src_rect.bottom - t.src_rect.top).max(1);
            let dst_w = (d.right - d.left).max(1);
            let dst_h = (d.bottom - d.top).max(1);
            let off_x = (dst_w - src_w).max(0);
            let off_y = (dst_h - src_h).max(0) / 2;
            let lx = sx - d.left;
            let ly = sy - d.top;
            let src_x = t.src_rect.left + (lx - off_x).clamp(0, src_w - 1);
            let src_y = t.src_rect.top + (ly - off_y).clamp(0, src_h - 1);
            return Some((src_x, src_y, d));
        }
    }
    None
}

impl TrayMirrorHandle {
    pub fn new() -> Self {
        let shared = Arc::new(SharedMirrorState {
            targets: Mutex::new(Vec::new()),
            cmd_hwnd: AtomicIsize::new(0),
            active_popup: Mutex::new(None),
            popup_hidden: Mutex::new(None),
        });
        let worker_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("tf-tray-mirror".to_string())
            .spawn(move || mirror_thread(worker_shared))
            .ok();

        for _ in 0..40 {
            if shared.cmd_hwnd.load(Ordering::Acquire) != 0 {
                break;
            }
            thread::sleep(Duration::from_millis(2));
        }
        Self {
            shared,
            last_targets: Vec::new(),
            join,
        }
    }

    pub fn sync_targets(&mut self, targets: Vec<MirrorTarget>) {
        if targets == self.last_targets {
            if !targets.is_empty() {
                self.post_cmd(WM_CHECK_VISIBILITY);
            }
            return;
        }
        self.last_targets = targets.clone();
        if let Ok(mut g) = LIVE_MIRROR_TARGETS.get_or_init(|| Mutex::new(Vec::new())).lock() {
            *g = targets.clone();
        }
        if let Ok(mut guard) = self.shared.targets.lock() {
            *guard = targets;
        }
        self.post_cmd(WM_SYNC_TARGETS);
    }

    pub fn notify_tray_changed(&self) {
        if self.last_targets.is_empty() {
            return;
        }
        self.post_cmd(WM_TRAY_CHANGED);
    }

    fn post_cmd(&self, msg: u32) {
        let raw = self.shared.cmd_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Valid hidden command window owned by our mirror thread.
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }

    pub fn clear_all(&mut self) {
        self.sync_targets(Vec::new());
    }

    pub fn shutdown(mut self) {
        self.clear_all();
        let raw = self.shared.cmd_hwnd.load(Ordering::Acquire);
        if raw != 0 {
            // SAFETY: Tells mirror thread to destroy windows and exit its GetMessageW loop.
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut _)), WM_STOP_THREAD, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
    }
}

/// Reusable top-down 32-bit DIB surface to avoid per-tick GDI object churn.
struct DibSurface {
    dc: HDC,
    dib: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    dims: (i32, i32),
}

impl DibSurface {
    fn new() -> Self {
        Self {
            dc: HDC::default(),
            dib: HBITMAP::default(),
            old: HGDIOBJ::default(),
            bits: std::ptr::null_mut(),
            dims: (0, 0),
        }
    }

    fn free(&mut self) {
        // SAFETY: Frees GDI objects owned exclusively by this surface on the mirror thread.
        unsafe {
            if !self.dc.is_invalid() {
                if !self.old.is_invalid() {
                    let _ = SelectObject(self.dc, self.old);
                    self.old = HGDIOBJ::default();
                }
                if !self.dib.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(self.dib.0));
                    self.dib = HBITMAP::default();
                }
                let _ = DeleteDC(self.dc);
                self.dc = HDC::default();
            }
        }
        self.bits = std::ptr::null_mut();
        self.dims = (0, 0);
    }

    unsafe fn ensure(&mut self, screen_dc: HDC, w: i32, h: i32) -> bool {
        if self.dims == (w, h) && !self.dc.is_invalid() && !self.bits.is_null() {
            return true;
        }
        self.free();
        unsafe {
            let mdc = CreateCompatibleDC(Some(screen_dc));
            if mdc.is_invalid() {
                return false;
            }
            let (dib, bits) = create_top_down_dib(mdc, w, h);
            if dib.is_invalid() || bits.is_null() {
                if !dib.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(dib.0));
                }
                let _ = DeleteDC(mdc);
                return false;
            }
            let old = SelectObject(mdc, HGDIOBJ(dib.0));
            self.dc = mdc;
            self.dib = dib;
            self.old = old;
            self.bits = bits as *mut u8;
            self.dims = (w, h);
            true
        }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        self.free();
    }
}

struct MirrorWindow {
    hwnd: HWND,
    target: MirrorTarget,
    ctx_box: *mut WindowClickCtx,
    present_surf: DibSurface,
    last_hash: u64,
    last_size: (i32, i32),
    last_pos: (i32, i32),
    last_hover: Option<(RECT, bool)>,
    occluded: bool,
    occluder_hwnd: Option<HWND>,
}

struct WindowClickCtx {
    shared: Arc<SharedMirrorState>,
    cmd_hwnd: HWND,
    tray_id: u64,
    src_notify_hwnd: u64,
    src_rect: RECT,
    dst_rect: RECT,
    slots: Vec<RECT>,
    clock_screen_rect: Option<RECT>,
    hover_rect: Option<RECT>,
    pressed: bool,
    drag_start_local: Option<(i32, i32)>,
    tracking_leave: bool,
    mouse_down_captured_at: Option<Instant>,
    mouse_down_popups: Vec<(u64, String)>,
    mouse_down_active: Option<ActivePopup>,
}

struct CachedTrayCapture {
    src_w: i32,
    src_h: i32,
    premul: Vec<u8>,
    light_highlight: bool,
}

impl Drop for MirrorWindow {
    fn drop(&mut self) {
        if !self.hwnd.is_invalid() {
            // SAFETY: Detach user-data pointer before destroying the window.
            unsafe {
                SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
            }
        }
        if !self.ctx_box.is_null() {
            // SAFETY: Reclaims Box allocated in `create_mirror_window`.
            unsafe {
                drop(Box::from_raw(self.ctx_box));
            }
        }
    }
}

/// Timer cadence while at least one mirror is visible: 400ms burst after clicks/tray events,
/// otherwise a 2s idle safety tick (WinEvents already push `WM_TRAY_CHANGED` on real changes).
fn visible_cadence_ms(now: Instant, fast_until: Instant) -> u32 {
    if now < fast_until {
        TIMER_FAST_MS
    } else {
        TIMER_IDLE_MS
    }
}

struct PopupWatch {
    hooks: [HWINEVENTHOOK; 2],
    popup: u64,
    shared: Arc<SharedMirrorState>,
}

thread_local! {
    /// Pid-scoped WinEvent watch on the tracked active popup; lives on `mirror_thread` only.
    static POPUP_WATCH: RefCell<Option<PopupWatch>> = const { RefCell::new(None) };
}

fn unhook_all(hooks: [HWINEVENTHOOK; 2]) {
    for h in hooks {
        if !h.is_invalid() {
            // SAFETY: Unhooks a WinEvent hook installed by `arm_popup_watch` on this thread.
            unsafe {
                let _ = UnhookWinEvent(h);
            }
        }
    }
}

fn disarm_popup_watch() {
    if let Some(pw) = POPUP_WATCH.with(|w| w.try_borrow_mut().ok().and_then(|mut slot| slot.take())) {
        unhook_all(pw.hooks);
    }
}

/// Records the exact moment the tracked popup hides, so a mirror click whose pointer-down
/// light-dismissed the popup (before our `WM_MOUSEACTIVATE` snapshot) still counts as a toggle.
fn arm_popup_watch(shared: &Arc<SharedMirrorState>, popup: u64) {
    disarm_popup_watch();
    if let Ok(mut g) = shared.popup_hidden.lock() {
        *g = None;
    }
    let hwnd = HWND(popup as usize as *mut c_void);
    if !is_popup_still_visible(hwnd) {
        return;
    }
    let mut pid = 0u32;
    // SAFETY: Read-only owner-process lookup of a live popup window.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == 0 {
        return;
    }
    // SAFETY: Out-of-context hooks scoped to the popup's process; callbacks run on this thread's
    // message loop and are filtered to a single HWND.
    let hooks = [
        (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_CLOAKED),
    ]
    .map(|(min, max)| unsafe {
        SetWinEventHook(min, max, None, Some(popup_watch_proc), pid, 0, WINEVENT_OUTOFCONTEXT)
    });
    let stored = POPUP_WATCH.with(|w| {
        if let Ok(mut slot) = w.try_borrow_mut() {
            *slot = Some(PopupWatch {
                hooks,
                popup,
                shared: Arc::clone(shared),
            });
            true
        } else {
            false
        }
    });
    if !stored {
        unhook_all(hooks);
    }
}

unsafe extern "system" fn popup_watch_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != 0 || id_child != 0 || event == EVENT_OBJECT_SHOW {
        return;
    }
    let id = win32_api::hwnd_to_u64(hwnd);
    let fired = POPUP_WATCH.with(|w| {
        let mut slot = w.try_borrow_mut().ok()?;
        if slot.as_ref().is_some_and(|pw| pw.popup == id) {
            slot.take()
        } else {
            None
        }
    });
    if let Some(pw) = fired {
        if let Ok(mut g) = pw.shared.popup_hidden.lock() {
            *g = Some((id, Instant::now()));
        }
        unhook_all(pw.hooks);
    }
}

/// Adds the tracked popup to the mouse-down snapshot when it was light-dismissed by this very
/// pointer-down, so a same-slot click closes it instead of reopening it.
fn include_recently_dismissed(
    popups: &mut Vec<(u64, String)>,
    active: Option<&ActivePopup>,
    hidden: Option<(u64, Duration)>,
) {
    let (Some(active), Some((hidden_id, ago))) = (active, hidden) else {
        return;
    };
    if hidden_id == active.popup_hwnd
        && ago <= RECENT_DISMISS_WINDOW
        && !popups.iter().any(|(id, _)| *id == hidden_id)
    {
        popups.push((hidden_id, active.popup_cls.clone()));
    }
}

fn capture_mouse_down_state(ctx: &mut WindowClickCtx) {
    let mut popups = snapshot_visible_popups_with_class();
    let active = ctx.shared.active_popup.lock().ok().and_then(|g| g.clone());
    let hidden = ctx
        .shared
        .popup_hidden
        .lock()
        .ok()
        .and_then(|g| *g)
        .map(|(id, at)| (id, at.elapsed()));
    include_recently_dismissed(&mut popups, active.as_ref(), hidden);
    ctx.mouse_down_popups = popups;
    ctx.mouse_down_active = active;
    ctx.mouse_down_captured_at = Some(Instant::now());
}

fn set_timer_cadence(cmd_hwnd: HWND, current_ms: &mut u32, desired_ms: u32) {
    if *current_ms == desired_ms {
        return;
    }
    // SAFETY: Updates or cancels timer on our own hidden command window.
    unsafe {
        if desired_ms == 0 {
            let _ = KillTimer(Some(cmd_hwnd), TIMER_REFRESH_ID);
        } else {
            let _ = SetTimer(Some(cmd_hwnd), TIMER_REFRESH_ID, desired_ms, None);
        }
    }
    *current_ms = desired_ms;
}

fn mirror_thread(shared: Arc<SharedMirrorState>) {
    register_classes();

    // SAFETY: Creates one hidden command window owned by this thread for WM_APP / WM_TIMER dispatch.
    let cmd_hwnd = unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CreateWindowExW(
            Default::default(),
            CMD_CLASS,
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        )
        .unwrap_or_default()
    };
    if cmd_hwnd.is_invalid() {
        return;
    }
    shared.cmd_hwnd.store(cmd_hwnd.0 as isize, Ordering::Release);
    LIVE_MIRROR_CMD_HWND.store(cmd_hwnd.0 as isize, Ordering::Release);

    let mut windows: HashMap<u64, MirrorWindow> = HashMap::new();
    let mut timer_ms: u32 = 0;
    let mut fast_until = Instant::now();
    let mut last_redraw = Instant::now();
    let mut capture_surf = DibSurface::new();
    let mut cached_capture: Option<CachedTrayCapture> = None;
    let mut msg = MSG::default();

    // SAFETY: Standard Win32 message loop for this thread's command and mirror windows.
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            if msg.hwnd == cmd_hwnd {
                match msg.message {
                    WM_SYNC_TARGETS => {
                        let targets = shared
                            .targets
                            .lock()
                            .map(|g| g.clone())
                            .unwrap_or_default();
                        apply_targets(&shared, cmd_hwnd, &mut windows, &targets);
                        if windows.is_empty() {
                            set_timer_cadence(cmd_hwnd, &mut timer_ms, 0);
                            capture_surf.free();
                            cached_capture = None;
                        } else {
                            let _ = sync_visibility(&mut windows);
                            if windows.values().any(|w| !w.occluded) {
                                fast_until = Instant::now() + FAST_BURST_WINDOW;
                                set_timer_cadence(cmd_hwnd, &mut timer_ms, TIMER_FAST_MS);
                                redraw_all(&mut windows, &mut capture_surf, &mut cached_capture, true);
                                ensure_zorder(&windows);
                                last_redraw = Instant::now();
                            } else {
                                set_timer_cadence(cmd_hwnd, &mut timer_ms, TIMER_OCCLUDED_MS);
                            }
                        }
                        continue;
                    }
                    WM_CHECK_VISIBILITY => {
                        if !windows.is_empty() {
                            let revealed = sync_visibility(&mut windows);
                            if windows.values().any(|w| !w.occluded) {
                                if revealed {
                                    fast_until = Instant::now() + FAST_BURST_WINDOW;
                                    set_timer_cadence(cmd_hwnd, &mut timer_ms, TIMER_FAST_MS);
                                    redraw_all(
                                        &mut windows,
                                        &mut capture_surf,
                                        &mut cached_capture,
                                        true,
                                    );
                                    ensure_zorder(&windows);
                                    last_redraw = Instant::now();
                                } else {
                                    ensure_zorder(&windows);
                                    let desired = visible_cadence_ms(Instant::now(), fast_until);
                                    set_timer_cadence(cmd_hwnd, &mut timer_ms, desired);
                                }
                            } else {
                                set_timer_cadence(cmd_hwnd, &mut timer_ms, TIMER_OCCLUDED_MS);
                            }
                        }
                        continue;
                    }
                    WM_FORCE_REDRAW | WM_TRAY_CHANGED => {
                        if !windows.is_empty() {
                            let revealed = sync_visibility(&mut windows);
                            if windows.values().any(|w| !w.occluded) {
                                fast_until = Instant::now() + FAST_BURST_WINDOW;
                                set_timer_cadence(cmd_hwnd, &mut timer_ms, TIMER_FAST_MS);
                                redraw_all(
                                    &mut windows,
                                    &mut capture_surf,
                                    &mut cached_capture,
                                    revealed || msg.message == WM_FORCE_REDRAW,
                                );
                                ensure_zorder(&windows);
                                last_redraw = Instant::now();
                            } else {
                                set_timer_cadence(cmd_hwnd, &mut timer_ms, TIMER_OCCLUDED_MS);
                            }
                        }
                        continue;
                    }
                    WM_HOVER_REDRAW => {
                        if let Some(cap) = cached_capture.as_ref() {
                            redraw_hover_only(&mut windows, cap);
                        }
                        continue;
                    }
                    WM_TIMER => {
                        if !windows.is_empty() {
                            let revealed = sync_visibility(&mut windows);
                            if !windows.values().any(|w| !w.occluded) {
                                set_timer_cadence(cmd_hwnd, &mut timer_ms, TIMER_OCCLUDED_MS);
                                continue;
                            }
                            let now = Instant::now();
                            ensure_zorder(&windows);
                            let due = revealed
                                || now < fast_until
                                || last_redraw.elapsed() >= IDLE_REDRAW_AFTER;
                            if due {
                                redraw_all(
                                    &mut windows,
                                    &mut capture_surf,
                                    &mut cached_capture,
                                    revealed,
                                );
                                last_redraw = now;
                            }
                            set_timer_cadence(cmd_hwnd, &mut timer_ms, visible_cadence_ms(now, fast_until));
                        } else {
                            set_timer_cadence(cmd_hwnd, &mut timer_ms, 0);
                        }
                        continue;
                    }
                    WM_ARM_POPUP_WATCH => {
                        arm_popup_watch(&shared, msg.wParam.0 as u64);
                        continue;
                    }
                    WM_STOP_THREAD => {
                        disarm_popup_watch();
                        set_timer_cadence(cmd_hwnd, &mut timer_ms, 0);
                        windows.clear();
                        capture_surf.free();
                        let _ = DestroyWindow(cmd_hwnd);
                        PostQuitMessage(0);
                        break;
                    }
                    _ => {}
                }
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    disarm_popup_watch();
    LIVE_MIRROR_CMD_HWND.store(0, Ordering::Release);
    shared.cmd_hwnd.store(0, Ordering::Release);
    windows.clear();
}

fn apply_targets(
    shared: &Arc<SharedMirrorState>,
    cmd_hwnd: HWND,
    windows: &mut HashMap<u64, MirrorWindow>,
    targets: &[MirrorTarget],
) {
    let live_ids: Vec<u64> = targets.iter().map(|t| t.tray_id).collect();
    windows.retain(|id, _| live_ids.contains(id));

    for t in targets {
        if let Some(win) = windows.get_mut(&t.tray_id) {
            win.target = t.clone();
            // SAFETY: `ctx_box` is valid for the lifetime of `MirrorWindow`.
            unsafe {
                (*win.ctx_box).tray_id = t.tray_id;
                (*win.ctx_box).src_notify_hwnd = t.src_notify_hwnd;
                (*win.ctx_box).src_rect = t.src_rect;
                (*win.ctx_box).dst_rect = t.dst_rect;
            }
        } else if let Some(win) = create_mirror_window(Arc::clone(shared), cmd_hwnd, t.clone()) {
            windows.insert(t.tray_id, win);
        }
    }
}

fn rect_covers(outer: RECT, inner: RECT) -> bool {
    outer.left <= inner.left
        && outer.top <= inner.top
        && outer.right >= inner.right
        && outer.bottom >= inner.bottom
}

fn is_ignored_occluder_class(cls: &str) -> bool {
    matches!(
        cls,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "WorkerW"
            | "Progman"
            | "NotifyIconOverflowWindow"
            | "Windows.UI.Core.CoreWindow"
            | "#32768"
            | "Xaml_WindowedPopupClass"
            | "Shell_InputSwitchTopLevelWindow"
            | "TaskbarFlow_TrayMirror"
            | "TaskbarFlow_LiquidGlass"
            | "TaskbarFlow_LiquidFlyout"
            | "TaskbarFlow_LiquidPreview"
    )
}

fn window_occludes_rect(hwnd: HWND, dst_rect: RECT) -> bool {
    // SAFETY: Read-only Win32 visibility, geometry, and style checks.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return false;
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() || !rect_covers(r, dst_rect) {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0)) != 0 {
            return false;
        }
        if win32_api::is_window_cloaked(hwnd) {
            return false;
        }
        let cls = win32_api::get_class_name(hwnd);
        if is_ignored_occluder_class(&cls) {
            return false;
        }
        let ext = win32_api::get_extended_frame_bounds(hwnd).unwrap_or(r);
        rect_covers(ext, dst_rect)
    }
}

/// Returns the HWND of a visible window stacked above `sec_tray` that covers `dst_rect`
/// (e.g. a fullscreen browser video or game on that monitor), or `None` when the tray is exposed.
/// Fast-paths in O(1) via the cached occluder during fullscreen playback and stops in 3-6 steps on
/// the normal desktop because `sec_tray` sits near the top of Z-order.
fn find_sec_tray_occluder(
    sec_tray: HWND,
    mirror_hwnd: HWND,
    dst_rect: RECT,
    cached: Option<HWND>,
) -> Option<HWND> {
    if !win32_api::is_valid_window(sec_tray) {
        return None;
    }
    // SAFETY: Read-only Win32 Z-order traversal.
    unsafe {
        if !IsWindowVisible(sec_tray).as_bool() {
            return Some(sec_tray);
        }
        let sec_topmost = win32_api::is_window_topmost(sec_tray);
        if let Some(occ) = cached
            && occ != sec_tray
            && occ != mirror_hwnd
            && win32_api::is_valid_window(occ)
            && window_occludes_rect(occ, dst_rect)
        {
            let occ_topmost = win32_api::is_window_topmost(occ);
            if (occ_topmost || !sec_topmost) && !win32_api::is_above_in_zorder(sec_tray, occ) {
                return Some(occ);
            }
        }
        let mut cur = GetTopWindow(None).ok()?;
        for _ in 0..512 {
            if cur.is_invalid() || cur == sec_tray {
                return None;
            }
            if cur != mirror_hwnd && window_occludes_rect(cur, dst_rect) {
                return Some(cur);
            }
            match GetWindow(cur, GW_HWNDNEXT) {
                Ok(next) if !next.is_invalid() => cur = next,
                _ => break,
            }
        }
        None
    }
}

/// Syncs each mirror's visibility with whether its `Shell_SecondaryTrayWnd` is covered by a
/// fullscreen window. Returns `true` if any previously hidden mirror just became visible.
fn sync_visibility(windows: &mut HashMap<u64, MirrorWindow>) -> bool {
    let mut newly_revealed = false;
    for win in windows.values_mut() {
        let now_occluded = if win.target.occluded {
            win.occluder_hwnd = None;
            true
        } else {
            let sec_tray = HWND(win.target.tray_id as usize as *mut c_void);
            let occ = find_sec_tray_occluder(sec_tray, win.hwnd, win.target.dst_rect, win.occluder_hwnd);
            win.occluder_hwnd = occ;
            occ.is_some()
        };
        if now_occluded && !win.occluded {
            win.occluded = true;
            // SAFETY: Hides our own mirror window without stealing focus when fullscreen covers D2.
            unsafe {
                let _ = ShowWindow(win.hwnd, SW_HIDE);
                (*win.ctx_box).hover_rect = None;
                (*win.ctx_box).pressed = false;
            }
            win.last_hover = None;
        } else if !now_occluded && win.occluded {
            win.occluded = false;
            win.last_size = (0, 0);
            newly_revealed = true;
        }
    }
    newly_revealed
}

/// Defensive fallback: because the mirror is owned by `Shell_SecondaryTrayWnd` without
/// `WS_EX_TOPMOST`, Win32 atomically mirrors the taskbar's Z-band. Never promote when `sec_tray`
/// is non-topmost (demoted behind a fullscreen app), as `SetWindowPos(HWND_TOPMOST)` on an owned
/// window pulls its owner above fullscreen.
fn ensure_zorder(windows: &HashMap<u64, MirrorWindow>) {
    for win in windows.values() {
        if win.occluded || win.target.occluded {
            continue;
        }
        let sec_tray = HWND(win.target.tray_id as usize as *mut c_void);
        if !win32_api::is_valid_window(win.hwnd) || !win32_api::is_valid_window(sec_tray) {
            continue;
        }
        if !unsafe { IsWindowVisible(sec_tray) }.as_bool() {
            continue;
        }
        let sec_topmost = win32_api::is_window_topmost(sec_tray);
        let mirror_topmost = win32_api::is_window_topmost(win.hwnd);
        if !sec_topmost {
            // Never yank a demoted taskbar above fullscreen; demote mirror if it was still topmost.
            if mirror_topmost {
                unsafe {
                    let _ = SetWindowPos(
                        win.hwnd,
                        Some(windows::Win32::UI::WindowsAndMessaging::HWND_NOTOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                    );
                }
            }
            continue;
        }
        let mirror_visible = unsafe { IsWindowVisible(win.hwnd) }.as_bool();
        if !mirror_visible || !mirror_topmost || !win32_api::is_above_in_zorder(win.hwnd, sec_tray) {
            // SAFETY: Safe because `sec_tray` is visible, topmost, and unoccluded; keeps mirror
            // above both `Shell_SecondaryTrayWnd` and `TaskbarFlow_LiquidGlass`.
            unsafe {
                let _ = SetWindowPos(
                    win.hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    }
}

fn create_mirror_window(
    shared: Arc<SharedMirrorState>,
    cmd_hwnd: HWND,
    target: MirrorTarget,
) -> Option<MirrorWindow> {
    let ctx = Box::into_raw(Box::new(WindowClickCtx {
        shared,
        cmd_hwnd,
        tray_id: target.tray_id,
        src_notify_hwnd: target.src_notify_hwnd,
        src_rect: target.src_rect,
        dst_rect: target.dst_rect,
        slots: Vec::new(),
        clock_screen_rect: None,
        hover_rect: None,
        pressed: false,
        drag_start_local: None,
        tracking_leave: false,
        mouse_down_captured_at: None,
        mouse_down_popups: Vec::new(),
        mouse_down_active: None,
    }));
    let owner_sec = HWND(target.tray_id as usize as *mut c_void);
    let owner_opt = win32_api::is_valid_window(owner_sec).then_some(owner_sec);
    // SAFETY: Creates our layered clickable mirror popup owned by `Shell_SecondaryTrayWnd` WITHOUT
    // `WS_EX_TOPMOST` so Win32 atomically matches the taskbar's Z-band (topmost on desktop, demoted
    // below fullscreen) and showing the mirror can never yank `Shell_SecondaryTrayWnd` above fullscreen.
    // Omit `WS_EX_NOACTIVATE` so `WM_MOUSEACTIVATE` can dynamically return `MA_ACTIVATE` when a
    // system flyout is open (natively dismissing ShellExperienceHost CoreWindow without WM_CLOSE)
    // while returning `MA_NOACTIVATE` for all normal clicks.
    let hwnd = unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW,
            MIRROR_CLASS,
            PCWSTR::null(),
            WS_POPUP,
            target.dst_rect.left,
            target.dst_rect.top,
            (target.dst_rect.right - target.dst_rect.left).max(1),
            (target.dst_rect.bottom - target.dst_rect.top).max(1),
            owner_opt,
            None,
            Some(hinst.into()),
            None,
        )
        .ok()?
    };
    // SAFETY: Associates `ctx` with `hwnd`; detached and freed in `MirrorWindow::drop`.
    unsafe {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as isize);
    }
    win32_api::set_excluded_from_peek(hwnd, true);
    Some(MirrorWindow {
        hwnd,
        target,
        ctx_box: ctx,
        present_surf: DibSurface::new(),
        last_hash: 0,
        last_size: (0, 0),
        last_pos: (i32::MIN, i32::MIN),
        last_hover: None,
        occluded: false,
        occluder_hwnd: None,
    })
}

fn detect_light_highlight(premul: &[u8]) -> bool {
    let mut sum_luma = 0u64;
    let mut count = 0u64;
    for px in premul.chunks_exact(4).step_by(8) {
        let a = u64::from(px[3]);
        if a > 120 {
            let luma = (u64::from(px[2]) * 77 + u64::from(px[1]) * 150 + u64::from(px[0]) * 29) >> 8;
            sum_luma += (luma * 255) / a;
            count += 1;
        }
    }
    count == 0 || (sum_luma / count) >= 115
}

fn redraw_all(
    windows: &mut HashMap<u64, MirrorWindow>,
    capture_surf: &mut DibSurface,
    cached: &mut Option<CachedTrayCapture>,
    force: bool,
) {
    let Some(first) = windows.values().find(|w| !w.occluded) else {
        return;
    };
    let notify_hwnd = HWND(first.target.src_notify_hwnd as *mut _);
    if !win32_api::is_valid_window(notify_hwnd) {
        return;
    }

    let prev_cap = cached.take();
    let mut premul_buf = Vec::new();
    let Some((src_w, src_h)) = capture_tray_premul_into(notify_hwnd, capture_surf, &mut premul_buf)
    else {
        *cached = prev_cap;
        return;
    };

    // Prevent primary-monitor hover highlight from bleeding onto secondary tray mirrors:
    // when the cursor is hovering primary `TrayNotifyWnd` without a mouse button pressed,
    // preserve the clean unhovered pixels of the hovered slot from the previous capture.
    if let Some(ref prev) = prev_cap
        && prev.src_w == src_w
        && prev.src_h == src_h
        && prev.premul.len() == premul_buf.len()
        && let Some(src_r) = win32_api::get_window_rect(notify_hwnd)
    {
        let mut cur_pt = POINT::default();
        let lbtn_down = unsafe {
            windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(
                i32::from(windows::Win32::UI::Input::KeyboardAndMouse::VK_LBUTTON.0),
            ) < 0
        };
        if !lbtn_down
            && unsafe { windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut cur_pt).is_ok() }
            && cur_pt.x >= src_r.left
            && cur_pt.x < src_r.right
            && cur_pt.y >= src_r.top
            && cur_pt.y < src_r.bottom
        {
            let rel_x = cur_pt.x - src_r.left;
            let rel_y = cur_pt.y - src_r.top;
            let src_slots = compute_tray_slots(notify_hwnd, src_r, src_r);
            if let Some(hslot) = slot_at(&src_slots, rel_x, rel_y) {
                let x0 = (hslot.left - 2).clamp(0, src_w) as usize;
                let x1 = (hslot.right + 2).clamp(0, src_w) as usize;
                let y0 = hslot.top.clamp(0, src_h) as usize;
                let y1 = hslot.bottom.clamp(0, src_h) as usize;
                let row_stride = (src_w as usize) * 4;
                for y in y0..y1 {
                    let s = y * row_stride + x0 * 4;
                    let e = y * row_stride + x1 * 4;
                    premul_buf[s..e].copy_from_slice(&prev.premul[s..e]);
                }
            }
        }
    }
    let hash = fnv1a_stride(&premul_buf);
    let light_highlight = detect_light_highlight(&premul_buf);
    let prev_changed = windows.values().any(|w| {
        !w.occluded
            && (w.last_hash != hash
                || w.last_size == (0, 0)
                || unsafe { (*w.ctx_box).slots.is_empty() })
    });

    if prev_changed || force {
        let clock_src = win32_api::find_child_by_class(notify_hwnd, "TrayClockWClass")
            .and_then(win32_api::get_window_rect);
        for win in windows.values_mut() {
            if win.occluded {
                continue;
            }
            let slots = compute_tray_slots(notify_hwnd, win.target.src_rect, win.target.dst_rect);
            let clock_screen = clock_src
                .map(|cr| map_src_rect_to_dst_screen(cr, win.target.src_rect, win.target.dst_rect));
            // SAFETY: Single-threaded access on `mirror_thread`.
            unsafe {
                (*win.ctx_box).slots = slots;
                (*win.ctx_box).clock_screen_rect = clock_screen;
            }
        }
    }

    for win in windows.values_mut() {
        if win.occluded {
            continue;
        }
        let dst_w = (win.target.dst_rect.right - win.target.dst_rect.left).max(1);
        let dst_h = (win.target.dst_rect.bottom - win.target.dst_rect.top).max(1);
        let pos = (win.target.dst_rect.left, win.target.dst_rect.top);
        let sz = (dst_w, dst_h);
        let hover = unsafe { (*win.ctx_box).hover_rect.map(|r| (r, (*win.ctx_box).pressed)) };

        if !force
            && win.last_hash == hash
            && win.last_size == sz
            && win.last_pos == pos
            && win.last_hover == hover
        {
            continue;
        }
        if present_mirror(
            win.hwnd,
            &mut win.present_surf,
            pos.0,
            pos.1,
            dst_w,
            dst_h,
            src_w,
            src_h,
            &premul_buf,
            hover,
            light_highlight,
        ) {
            win.last_hash = hash;
            win.last_size = sz;
            win.last_pos = pos;
            win.last_hover = hover;
        }
    }

    *cached = Some(CachedTrayCapture {
        src_w,
        src_h,
        premul: premul_buf,
        light_highlight,
    });
}

fn redraw_hover_only(windows: &mut HashMap<u64, MirrorWindow>, cap: &CachedTrayCapture) {
    for win in windows.values_mut() {
        if win.occluded {
            continue;
        }
        let hover = unsafe { (*win.ctx_box).hover_rect.map(|r| (r, (*win.ctx_box).pressed)) };
        if win.last_hover == hover {
            continue;
        }
        let dst_w = (win.target.dst_rect.right - win.target.dst_rect.left).max(1);
        let dst_h = (win.target.dst_rect.bottom - win.target.dst_rect.top).max(1);
        let pos = (win.target.dst_rect.left, win.target.dst_rect.top);
        if present_mirror(
            win.hwnd,
            &mut win.present_surf,
            pos.0,
            pos.1,
            dst_w,
            dst_h,
            cap.src_w,
            cap.src_h,
            &cap.premul,
            hover,
            cap.light_highlight,
        ) {
            win.last_hover = hover;
        }
    }
}

fn capture_tray_premul_into(
    notify: HWND,
    surf: &mut DibSurface,
    out: &mut Vec<u8>,
) -> Option<(i32, i32)> {
    let rect = win32_api::get_window_rect(notify)?;
    let w = (rect.right - rect.left).clamp(0, 640);
    let h = (rect.bottom - rect.top).clamp(0, 96);
    if w < 16 || h < 16 {
        return None;
    }

    // SAFETY: Reuses persistent GDI DIB surface on `mirror_thread`, capturing `TrayNotifyWnd` into `out`.
    unsafe {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return None;
        }
        let ensured = surf.ensure(sdc, w, h);
        let _ = ReleaseDC(None, sdc);
        if !ensured {
            return None;
        }
        let px_len = (w as usize) * (h as usize) * 4;
        // Clear persistent DIB before PrintWindow so transparent TrayNotifyWnd redraws never
        // ghost/stack old clock digits when tray width or time text shifts.
        std::ptr::write_bytes(surf.bits, 0, px_len);
        let ok = PrintWindow(notify, surf.dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        if !ok {
            return None;
        }
        let pixels = std::slice::from_raw_parts(surf.bits as *const u8, px_len);
        tray_bgra_to_premul_overlay_into(pixels, w as usize, h as usize, 1, out);
        // Reject transient empty/blank captures (e.g. mid-DWM reset, Aero Peek, or Win+D) so we
        // keep the last valid tray image instead of wiping the secondary mirror blank.
        let visible_px = out
            .chunks_exact(4)
            .step_by(4)
            .filter(|p| p[3] > 8)
            .take(8)
            .count();
        if visible_px < 4 {
            return None;
        }
        Some((w, h))
    }
}

#[allow(clippy::too_many_arguments)]
fn present_mirror(
    hwnd: HWND,
    surf: &mut DibSurface,
    dst_x: i32,
    dst_y: i32,
    dst_w: i32,
    dst_h: i32,
    src_w: i32,
    src_h: i32,
    src_premul: &[u8],
    hover: Option<(RECT, bool)>,
    light_highlight: bool,
) -> bool {
    // SAFETY: Reuses persistent DIB sized to `(dst_w, dst_h)`, blits tray pixels and hover highlight,
    // and updates layered overlay without recreating GDI handles or perturbing Z-order.
    unsafe {
        let sdc = GetDC(None);
        if sdc.is_invalid() {
            return false;
        }
        if !surf.ensure(sdc, dst_w, dst_h) {
            let _ = ReleaseDC(None, sdc);
            return false;
        }
        let dst_len = (dst_w as usize) * (dst_h as usize) * 4;
        let dst_buf = std::slice::from_raw_parts_mut(surf.bits, dst_len);
        for px in dst_buf.chunks_exact_mut(4) {
            px[0] = 0;
            px[1] = 0;
            px[2] = 0;
            px[3] = 1;
        }

        let copy_w = src_w.min(dst_w) as usize;
        let copy_h = src_h.min(dst_h) as usize;
        let off_y = ((dst_h - src_h).max(0) / 2) as usize;
        let off_x = (dst_w - src_w).max(0) as usize;
        for y in 0..copy_h {
            let s_off = y * (src_w as usize) * 4;
            let d_off = ((y + off_y) * (dst_w as usize) + off_x) * 4;
            dst_buf[d_off..d_off + copy_w * 4]
                .copy_from_slice(&src_premul[s_off..s_off + copy_w * 4]);
        }

        if let Some((hr, pressed)) = hover {
            let ha: u32 = match (light_highlight, pressed) {
                (true, false) => 34,
                (true, true) => 56,
                (false, false) => 24,
                (false, true) => 42,
            };
            let hc: u32 = if light_highlight { ha } else { 0 };
            let x0 = hr.left.clamp(0, dst_w) as usize;
            let x1 = hr.right.clamp(0, dst_w) as usize;
            let y0 = hr.top.clamp(0, dst_h) as usize;
            let y1 = hr.bottom.clamp(0, dst_h) as usize;
            for y in y0..y1 {
                let row = y * (dst_w as usize);
                for x in x0..x1 {
                    let i = (row + x) * 4;
                    let sa = u32::from(dst_buf[i + 3]);
                    let inv = 255 - sa;
                    let add_c = (hc * inv + 127) / 255;
                    let add_a = (ha * inv + 127) / 255;
                    dst_buf[i] = (u32::from(dst_buf[i]) + add_c).min(255) as u8;
                    dst_buf[i + 1] = (u32::from(dst_buf[i + 1]) + add_c).min(255) as u8;
                    dst_buf[i + 2] = (u32::from(dst_buf[i + 2]) + add_c).min(255) as u8;
                    dst_buf[i + 3] = (sa + add_a).min(255) as u8;
                }
            }
        }

        let dst_pt = POINT { x: dst_x, y: dst_y };
        let sz = SIZE { cx: dst_w, cy: dst_h };
        let src_pt = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let ok = UpdateLayeredWindow(
            hwnd,
            Some(sdc),
            Some(&dst_pt),
            Some(&sz),
            Some(surf.dc),
            Some(&src_pt),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        )
        .is_ok();
        let _ = SetWindowPos(
            hwnd,
            None,
            dst_x,
            dst_y,
            dst_w,
            dst_h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = ReleaseDC(None, sdc);
        ok
    }
}

fn fnv1a_stride(buf: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in buf.iter().step_by(4) {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

unsafe fn create_top_down_dib(hdc: HDC, w: i32, h: i32) -> (HBITMAP, *mut c_void) {
    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits: *mut c_void = std::ptr::null_mut();
    let dib = unsafe {
        CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).unwrap_or_default()
    };
    (dib, bits)
}

#[inline]
fn pack_i16_pair(lo: i32, hi: i32) -> usize {
    let l = (lo as i16 as u16) as usize;
    let h = (hi as i16 as u16) as usize;
    (h << 16) | l
}

fn monitor_work_area(x: i32, y: i32) -> RECT {
    // SAFETY: Standard Win32 monitor query by screen coordinates.
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            mi.rcWork
        } else {
            RECT {
                left: x - 400,
                top: 0,
                right: x + 400,
                bottom: y,
            }
        }
    }
}

/// Finds the smallest visible child HWND inside `notify` whose screen rect contains `(sx, sy)`.
fn find_child_at(notify: HWND, sx: i32, sy: i32) -> Option<(HWND, RECT, String)> {
    struct State {
        sx: i32,
        sy: i32,
        best: Option<(HWND, RECT, i64)>,
    }
    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let st = unsafe { &mut *(lparam.0 as *mut State) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
            return BOOL(1);
        }
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        if w <= 0 || h <= 0 {
            return BOOL(1);
        }
        if st.sx >= r.left && st.sx < r.right && st.sy >= r.top && st.sy < r.bottom {
            let area = i64::from(w) * i64::from(h);
            let replace = match st.best {
                None => true,
                Some((_, _, best_area)) => area <= best_area,
            };
            if replace {
                st.best = Some((hwnd, r, area));
            }
        }
        BOOL(1)
    }

    let mut st = State {
        sx,
        sy,
        best: None,
    };
    // SAFETY: Enumerates direct and nested child windows of `TrayNotifyWnd`.
    unsafe {
        let _ = EnumChildWindows(Some(notify), Some(enum_proc), LPARAM(&mut st as *mut _ as isize));
    }
    let (hwnd, rect, _) = st.best?;
    let cls = win32_api::get_class_name(hwnd);
    Some((hwnd, rect, cls))
}

#[derive(Clone, Copy)]
struct TrayIconTarget {
    owner_hwnd: HWND,
    uid: u32,
    callback_msg: u32,
    version: u32,
}

/// Reads the visible `TBBUTTON` + `TRAYDATA` under `(client_x, client_y)` from Explorer's
/// `ToolbarWindow32` without injecting code or moving the mouse cursor.
fn find_toolbar_icon_at(toolbar: HWND, client_x: i32, client_y: i32) -> Option<TrayIconTarget> {
    // SAFETY: Uses documented cross-process `TB_GETBUTTON`/`TB_GETITEMRECT` + `ReadProcessMemory`
    // against same-integrity-level `explorer.exe`, freeing remote memory and process handle before return.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(toolbar, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let count = SendMessageW(toolbar, TB_BUTTONCOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize;
        if count == 0 || count > 256 {
            return None;
        }

        let hproc = OpenProcess(PROCESS_VM_READ | PROCESS_VM_OPERATION, false, pid).ok()?;
        let remote = VirtualAllocEx(hproc, None, 256, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if remote.is_null() {
            let _ = CloseHandle(hproc);
            return None;
        }

        let mut found: Option<TrayIconTarget> = None;
        let mut btn_buf = [0u8; 32]; // x64 TBBUTTON = 32 bytes
        let mut rc_buf = [0u8; 16];
        let mut td_buf = [0u8; 64];
        let mut read = 0usize;

        for i in 0..count {
            if SendMessageW(
                toolbar,
                TB_GETBUTTON,
                Some(WPARAM(i)),
                Some(LPARAM(remote as isize)),
            )
            .0 == 0
            {
                continue;
            }
            if ReadProcessMemory(
                hproc,
                remote,
                btn_buf.as_mut_ptr().cast(),
                btn_buf.len(),
                Some(&mut read),
            )
            .is_err()
            {
                continue;
            }
            let fs_state = btn_buf[8];
            if (fs_state as u32 & TBSTATE_HIDDEN) != 0 {
                continue;
            }

            if SendMessageW(
                toolbar,
                TB_GETITEMRECT,
                Some(WPARAM(i)),
                Some(LPARAM(remote as isize)),
            )
            .0 == 0
            {
                continue;
            }
            if ReadProcessMemory(
                hproc,
                remote,
                rc_buf.as_mut_ptr().cast(),
                rc_buf.len(),
                Some(&mut read),
            )
            .is_err()
            {
                continue;
            }
            let left = i32::from_le_bytes([rc_buf[0], rc_buf[1], rc_buf[2], rc_buf[3]]);
            let top = i32::from_le_bytes([rc_buf[4], rc_buf[5], rc_buf[6], rc_buf[7]]);
            let right = i32::from_le_bytes([rc_buf[8], rc_buf[9], rc_buf[10], rc_buf[11]]);
            let bottom = i32::from_le_bytes([rc_buf[12], rc_buf[13], rc_buf[14], rc_buf[15]]);
            if client_x < left || client_x >= right || client_y < top || client_y >= bottom {
                continue;
            }

            let dw_data = usize::from_le_bytes([
                btn_buf[16], btn_buf[17], btn_buf[18], btn_buf[19],
                btn_buf[20], btn_buf[21], btn_buf[22], btn_buf[23],
            ]);
            if dw_data == 0 {
                continue;
            }
            if ReadProcessMemory(
                hproc,
                dw_data as *const c_void,
                td_buf.as_mut_ptr().cast(),
                td_buf.len(),
                Some(&mut read),
            )
            .is_err()
            {
                continue;
            }
            let raw_hwnd = u64::from_le_bytes([
                td_buf[0], td_buf[1], td_buf[2], td_buf[3],
                td_buf[4], td_buf[5], td_buf[6], td_buf[7],
            ]);
            let uid = u32::from_le_bytes([td_buf[8], td_buf[9], td_buf[10], td_buf[11]]);
            let callback_msg = u32::from_le_bytes([td_buf[12], td_buf[13], td_buf[14], td_buf[15]]);
            let version = u32::from_le_bytes([td_buf[20], td_buf[21], td_buf[22], td_buf[23]]);
            if raw_hwnd != 0 && callback_msg != 0 {
                found = Some(TrayIconTarget {
                    owner_hwnd: HWND(raw_hwnd as usize as *mut c_void),
                    uid,
                    callback_msg,
                    version,
                });
                break;
            }
        }

        let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(hproc);
        found
    }
}

/// Invokes MSAA `IAccessible::accDoDefaultAction(CHILDID_SELF)` on a native shell control
/// (e.g. secondary `ClockButton`, primary `TrayClockWClass`, `InputIndicatorButton`).
/// Works even when the secondary `ClockButton` is hidden (`vis=False`, 0-width) and toggles
/// Clock/Input flyouts natively without ever restarting `ShellExperienceHost` or `explorer.exe`.
fn invoke_msaa_default(hwnd: HWND) -> bool {
    if !win32_api::is_valid_window(hwnd) {
        return false;
    }
    // SAFETY: Standard oleacc MSAA default-action call on a valid Explorer control HWND.
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let mut raw: *mut c_void = std::ptr::null_mut();
        let ok = AccessibleObjectFromWindow(
            hwnd,
            OBJID_CLIENT.0 as u32,
            &IAccessible::IID,
            &mut raw,
        )
        .is_ok()
            && !raw.is_null();
        let invoked = if ok {
            let acc: IAccessible = IAccessible::from_raw(raw);
            acc.accDoDefaultAction(&VARIANT::from(0i32)).is_ok()
        } else {
            false
        };
        if com_ok {
            CoUninitialize();
        }
        invoked
    }
}

fn find_input_indicator_button(notify: HWND) -> Option<HWND> {
    win32_api::find_child_by_class(notify, "TrayInputIndicatorWClass")
        .and_then(|wrap| win32_api::find_child_by_class(wrap, "InputIndicatorButton"))
        .or_else(|| win32_api::find_child_by_class(notify, "InputIndicatorButton"))
}

/// Invokes the UI Automation `InvokePattern` of the `TrayNotifyWnd` descendant at `(sx, sy)`.
/// Used for Windows 10 XAML flyout icons (Volume, Network, Windows Update, Show Desktop) without
/// moving the cursor.
fn invoke_uia_button_at(notify: HWND, sx: i32, sy: i32) -> bool {
    // SAFETY: Standard MTA COM UI Automation call confined to this worker thread.
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let res = (|| -> Option<bool> {
            let uia: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER).ok()?;
            let root = uia.ElementFromHandle(notify).ok()?;
            let cond = uia.CreateTrueCondition().ok()?;
            let arr = root.FindAll(TreeScope_Descendants, &cond).ok()?;
            let len = arr.Length().ok()?;
            let mut best_area = i64::MAX;
            let mut best_invoke: Option<IUIAutomationInvokePattern> = None;

            for i in 0..len {
                let Ok(el) = arr.GetElement(i) else { continue };
                let Ok(r) = el.CurrentBoundingRectangle() else { continue };
                let w = r.right - r.left;
                let h = r.bottom - r.top;
                if w <= 0 || h <= 0 {
                    continue;
                }
                if sx >= r.left && sx < r.right && sy >= r.top && sy < r.bottom {
                    let Ok(pat_unk) = el.GetCurrentPattern(UIA_InvokePatternId) else { continue };
                    let Ok(inv) = pat_unk.cast::<IUIAutomationInvokePattern>() else { continue };
                    let area = i64::from(w) * i64::from(h);
                    if area <= best_area {
                        best_area = area;
                        best_invoke = Some(inv);
                    }
                }
            }
            if let Some(inv) = best_invoke {
                Some(inv.Invoke().is_ok())
            } else {
                Some(false)
            }
        })();
        if com_ok {
            CoUninitialize();
        }
        res.unwrap_or(false)
    }
}

fn allow_target_foreground(hwnd: HWND) {
    // SAFETY: Grants the tray icon owner permission to bring its window/menu to the foreground.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
    }
}

fn dispatch_tray_icon_callback(icon: TrayIconTarget, click_x: i32, click_y: i32, kind: ClickKind) {
    allow_target_foreground(icon.owner_hwnd);
    // SAFETY: Posts documented `Shell_NotifyIcon` callback messages directly to the tray icon's owner HWND.
    unsafe {
        if icon.version >= 4 {
            let wp = WPARAM(pack_i16_pair(click_x, click_y));
            let send = |msg_id: u32| {
                let lp = LPARAM(pack_i16_pair(msg_id as i32, icon.uid as i32) as isize);
                let _ = PostMessageW(Some(icon.owner_hwnd), icon.callback_msg, wp, lp);
            };
            match kind {
                ClickKind::Left => {
                    send(WM_LBUTTONDOWN);
                    send(WM_LBUTTONUP);
                    send(NIN_SELECT);
                }
                ClickKind::LeftDouble => {
                    send(WM_LBUTTONDBLCLK);
                    send(WM_LBUTTONUP);
                    send(NIN_SELECT);
                }
                ClickKind::Right => {
                    send(WM_RBUTTONDOWN);
                    thread::sleep(Duration::from_millis(8));
                    send(WM_RBUTTONUP);
                    send(WM_CONTEXTMENU);
                }
                ClickKind::Middle => {
                    send(WM_MBUTTONDOWN);
                    send(WM_MBUTTONUP);
                }
            }
        } else {
            let wp = WPARAM(icon.uid as usize);
            let send = |msg_id: u32| {
                let _ = PostMessageW(Some(icon.owner_hwnd), icon.callback_msg, wp, LPARAM(msg_id as isize));
            };
            match kind {
                ClickKind::Left => {
                    send(WM_LBUTTONDOWN);
                    thread::sleep(Duration::from_millis(8));
                    send(WM_LBUTTONUP);
                }
                ClickKind::LeftDouble => {
                    send(WM_LBUTTONDBLCLK);
                    send(WM_LBUTTONUP);
                }
                ClickKind::Right => {
                    send(WM_RBUTTONDOWN);
                    thread::sleep(Duration::from_millis(8));
                    send(WM_RBUTTONUP);
                    send(WM_CONTEXTMENU);
                }
                ClickKind::Middle => {
                    send(WM_MBUTTONDOWN);
                    send(WM_MBUTTONUP);
                }
            }
        }
    }
}

/// Enumerates exact interactive slot rectangles inside `TrayNotifyWnd` in mirror-local coordinates
/// so hover/pressed highlights match native Windows 10 tray tiles 1-to-1.
fn compute_tray_slots(notify: HWND, src_rect: RECT, dst_rect: RECT) -> Vec<RECT> {
    let src_w = (src_rect.right - src_rect.left).max(1);
    let src_h = (src_rect.bottom - src_rect.top).max(1);
    let dst_w = (dst_rect.right - dst_rect.left).max(1);
    let dst_h = (dst_rect.bottom - dst_rect.top).max(1);
    let off_x = (dst_w - src_w).max(0);
    let off_y = (dst_h - src_h).max(0) / 2;

    struct State {
        src_left: i32,
        src_top: i32,
        off_x: i32,
        off_y: i32,
        dst_h: i32,
        slots: Vec<RECT>,
        has_input_btn: bool,
        input_container: Option<RECT>,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let st = unsafe { &mut *(lparam.0 as *mut State) };
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            return BOOL(1);
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() || r.right <= r.left || r.bottom <= r.top
        {
            return BOOL(1);
        }
        let cls = win32_api::get_class_name(hwnd);
        let to_local = |sr: RECT| RECT {
            left: sr.left - st.src_left + st.off_x,
            top: (sr.top - st.src_top + st.off_y).clamp(0, st.dst_h),
            right: sr.right - st.src_left + st.off_x,
            bottom: (sr.bottom - st.src_top + st.off_y).clamp(0, st.dst_h),
        };
        match cls.as_str() {
            "Button" | "TrayClockWClass" | "TrayShowDesktopButtonWClass" => {
                st.slots.push(to_local(r));
            }
            "InputIndicatorButton" => {
                st.has_input_btn = true;
                st.slots.push(to_local(r));
            }
            "TrayInputIndicatorWClass" => {
                st.input_container = Some(to_local(r));
            }
            "ToolbarWindow32" => {
                for br in read_toolbar_item_rects(hwnd) {
                    st.slots.push(RECT {
                        left: (r.left + br.left) - st.src_left + st.off_x,
                        top: 0,
                        right: (r.left + br.right) - st.src_left + st.off_x,
                        bottom: st.dst_h,
                    });
                }
            }
            _ => {}
        }
        BOOL(1)
    }

    let mut st = State {
        src_left: src_rect.left,
        src_top: src_rect.top,
        off_x,
        off_y,
        dst_h,
        slots: Vec::with_capacity(12),
        has_input_btn: false,
        input_container: None,
    };
    // SAFETY: Enumerates visible child controls of `TrayNotifyWnd`.
    unsafe {
        let _ = EnumChildWindows(Some(notify), Some(enum_proc), LPARAM(&mut st as *mut _ as isize));
    }
    if !st.has_input_btn
        && let Some(rc) = st.input_container
    {
        st.slots.push(rc);
    }
    st.slots
}

fn read_toolbar_item_rects(toolbar: HWND) -> Vec<RECT> {
    let mut rects = Vec::new();
    // SAFETY: Reads visible toolbar button rectangles via `TB_GETBUTTON`/`TB_GETITEMRECT`.
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(toolbar, Some(&mut pid));
        if pid == 0 {
            return rects;
        }
        let count = SendMessageW(toolbar, TB_BUTTONCOUNT, Some(WPARAM(0)), Some(LPARAM(0))).0 as usize;
        if count == 0 || count > 128 {
            return rects;
        }
        let Ok(hproc) = OpenProcess(PROCESS_VM_READ | PROCESS_VM_OPERATION, false, pid) else {
            return rects;
        };
        let remote = VirtualAllocEx(hproc, None, 64, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
        if remote.is_null() {
            let _ = CloseHandle(hproc);
            return rects;
        }
        let mut btn_buf = [0u8; 32];
        let mut rc_buf = [0u8; 16];
        let mut read = 0usize;
        for i in 0..count {
            if SendMessageW(toolbar, TB_GETBUTTON, Some(WPARAM(i)), Some(LPARAM(remote as isize))).0 == 0
                || ReadProcessMemory(hproc, remote, btn_buf.as_mut_ptr().cast(), btn_buf.len(), Some(&mut read)).is_err()
            {
                continue;
            }
            if (btn_buf[8] as u32 & TBSTATE_HIDDEN) != 0 {
                continue;
            }
            if SendMessageW(toolbar, TB_GETITEMRECT, Some(WPARAM(i)), Some(LPARAM(remote as isize))).0 == 0
                || ReadProcessMemory(hproc, remote, rc_buf.as_mut_ptr().cast(), rc_buf.len(), Some(&mut read)).is_err()
            {
                continue;
            }
            let r = RECT {
                left: i32::from_le_bytes([rc_buf[0], rc_buf[1], rc_buf[2], rc_buf[3]]),
                top: i32::from_le_bytes([rc_buf[4], rc_buf[5], rc_buf[6], rc_buf[7]]),
                right: i32::from_le_bytes([rc_buf[8], rc_buf[9], rc_buf[10], rc_buf[11]]),
                bottom: i32::from_le_bytes([rc_buf[12], rc_buf[13], rc_buf[14], rc_buf[15]]),
            };
            if r.right > r.left && r.bottom > r.top {
                rects.push(r);
            }
        }
        let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
        let _ = CloseHandle(hproc);
    }
    rects
}

fn is_relocatable_popup_class(cls: &str) -> bool {
    matches!(
        cls,
        "NotifyIconOverflowWindow"
            | "Windows.UI.Core.CoreWindow"
            | "Xaml_WindowedPopupClass"
            | "Shell_InputSwitchTopLevelWindow"
            | "#32768"
            | "TopLevelWindowForOverflowXamlIsland"
    )
}

/// Enumerates ALL top-level windows across every Z-order band (including Windows 10 UWP
/// `ZBID_SYSTEM_TOOLS` flyouts like Volume, Network, and Clock that `EnumWindows` skips!).
fn for_each_top_window(mut f: impl FnMut(HWND) -> bool) {
    // SAFETY: Standard `FindWindowExW` sibling traversal across the desktop's top-level windows.
    unsafe {
        let mut cur: Option<HWND> = None;
        for _ in 0..4096 {
            let Ok(next) = FindWindowExW(None, cur, PCWSTR::null(), PCWSTR::null()) else {
                break;
            };
            if next.is_invalid() {
                break;
            }
            if !f(next) {
                break;
            }
            cur = Some(next);
        }
    }
}

fn snapshot_visible_popups() -> HashSet<u64> {
    snapshot_visible_popups_with_class()
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

fn snapshot_visible_popups_with_class() -> Vec<(u64, String)> {
    let mut list = Vec::new();
    for_each_top_window(|hwnd| {
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() || win32_api::is_window_cloaked(hwnd) {
            return true;
        }
        let cls = win32_api::get_class_name(hwnd);
        if !is_relocatable_popup_class(&cls) {
            return true;
        }
        if let Some(r) = win32_api::get_window_rect(hwnd) {
            let w = r.right - r.left;
            let h = r.bottom - r.top;
            if w < 40 || h < 40 {
                return true;
            }
            // Skip full-screen ShellExperienceHost overlays (Start Menu / Search).
            let work = monitor_work_area((r.left + r.right) / 2, (r.top + r.bottom) / 2);
            let mw = (work.right - work.left).max(1);
            let mh = (work.bottom - work.top).max(1);
            if cls == "Windows.UI.Core.CoreWindow" && w >= mw - 40 && h >= mh - 40 {
                return true;
            }
            list.push((win32_api::hwnd_to_u64(hwnd), cls));
        }
        true
    });
    list
}

fn decide_click_action(
    clicked_slot: &SlotKey,
    mouse_down_popups: &[(u64, String)],
    mouse_down_active: Option<&ActivePopup>,
) -> ClickDecision {
    if mouse_down_popups.is_empty() {
        return ClickDecision::OpenOnly;
    }

    let same_as_tracked = mouse_down_active.is_some_and(|active| {
        active.slot == *clicked_slot
            && mouse_down_popups
                .iter()
                .any(|(id, cls)| *id == active.popup_hwnd || *cls == active.popup_cls)
    });
    let same_by_class = match clicked_slot {
        SlotKey::Chevron => mouse_down_popups.iter().any(|(_, c)| {
            c == "NotifyIconOverflowWindow" || c == "TopLevelWindowForOverflowXamlIsland"
        }),
        SlotKey::InputIndicator => mouse_down_popups
            .iter()
            .any(|(_, c)| c == "Shell_InputSwitchTopLevelWindow"),
        _ => false,
    };

    if same_as_tracked || same_by_class {
        ClickDecision::CloseOnly(mouse_down_popups.to_vec())
    } else {
        ClickDecision::DismissThenOpen(mouse_down_popups.to_vec())
    }
}

fn is_popup_still_visible(hwnd: HWND) -> bool {
    win32_api::is_valid_window(hwnd)
        && unsafe { IsWindowVisible(hwnd) }.as_bool()
        && !win32_api::is_window_cloaked(hwnd)
}

fn wait_until_hidden(hwnd: HWND, max: Duration) -> bool {
    let deadline = Instant::now() + max;
    loop {
        if !is_popup_still_visible(hwnd) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

/// Light-dismisses flyouts the way a real taskbar click does: foreground moves to the clicked
/// `Shell_SecondaryTrayWnd` (the mirror's owner, so Z-order stays atomic and flicker-free).
fn transfer_focus_for_dismiss(sec_tray: HWND, mirror_hwnd: HWND) {
    let target = if win32_api::is_valid_window(sec_tray) {
        sec_tray
    } else {
        mirror_hwnd
    };
    if !win32_api::is_valid_window(target) {
        return;
    }
    // SAFETY: Foreground hand-off to a shell window on an explicit user click; no input injection.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let _ = SetForegroundWindow(target);
    }
}

/// Cleanly dismisses an open tray flyout or context menu. Never `ShowWindow(SW_HIDE)` /
/// `WM_CLOSE` on Windows 10 UWP `CoreWindow` or DirectUI `Shell_InputSwitchTopLevelWindow`
/// singletons (that breaks `ShellExperienceHost` flyouts or crashes `explorer.exe` in `DUI70.dll`).
/// Toggle re-clicks are only a last resort because they reopen a popup that is already closing.
fn dismiss_popup(popup_id: u64, cls: &str, notify: HWND, sec_tray: HWND, mirror_hwnd: HWND) {
    let hwnd = HWND(popup_id as usize as *mut c_void);
    if !is_popup_still_visible(hwnd) {
        return;
    }
    if cls == "#32768" {
        // SAFETY: Standard menu-mode cancellation messages to a context menu window.
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CANCELMODE, WPARAM(0), LPARAM(0));
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
        return;
    }
    transfer_focus_for_dismiss(sec_tray, mirror_hwnd);
    if wait_until_hidden(hwnd, DISMISS_GRACE) {
        return;
    }
    // SAFETY: Non-destructive per-class fallbacks, each re-checked right before posting.
    unsafe {
        match cls {
            "NotifyIconOverflowWindow" | "TopLevelWindowForOverflowXamlIsland" => {
                // Synthetic WA_INACTIVE hides the overflow without toggling the chevron.
                let _ = PostMessageW(Some(hwnd), WM_ACTIVATE, WPARAM(0), LPARAM(0));
                if !wait_until_hidden(hwnd, DISMISS_GRACE)
                    && let Some(btn) = win32_api::find_child_by_class(notify, "Button")
                {
                    let _ = PostMessageW(Some(btn), BM_CLICK, WPARAM(0), LPARAM(0));
                }
            }
            "Shell_InputSwitchTopLevelWindow" => {
                // DirectUI singleton: toggle via MSAA on InputIndicatorButton, never WM_CLOSE.
                if is_popup_still_visible(hwnd) {
                    let _ = find_input_indicator_button(notify).is_some_and(invoke_msaa_default);
                }
            }
            _ => {
                // CoreWindow (Clock, Volume, Network) & XAML popups: `SC_MINIMIZE` cloaks them
                // without restarting ShellExperienceHost and allows instant reopen.
                if is_popup_still_visible(hwnd) {
                    let _ = PostMessageW(
                        Some(hwnd),
                        WM_SYSCOMMAND,
                        WPARAM(SC_MINIMIZE as usize),
                        LPARAM(0),
                    );
                }
            }
        }
    }
}

fn dismiss_popups_and_wait(
    popups: &[(u64, String)],
    notify: HWND,
    sec_tray: HWND,
    mirror_hwnd: HWND,
    wait_for_close: bool,
) {
    for (id, cls) in popups {
        dismiss_popup(*id, cls, notify, sec_tray, mirror_hwnd);
    }
    if !wait_for_close || popups.is_empty() {
        return;
    }
    let deadline = Instant::now() + CROSS_DISMISS_WAIT;
    while Instant::now() < deadline {
        let any_open = popups
            .iter()
            .any(|(id, _)| is_popup_still_visible(HWND(*id as usize as *mut c_void)));
        if !any_open {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn find_new_popup(
    before: &HashSet<u64>,
    target_work: RECT,
) -> Option<(HWND, String, RECT, bool, bool)> {
    let target_w = (target_work.right - target_work.left).max(1);
    let target_h = (target_work.bottom - target_work.top).max(1);
    let mut found: Option<(HWND, String, RECT, bool, bool)> = None;

    for_each_top_window(|hwnd| {
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() || win32_api::is_window_cloaked(hwnd) {
            return true;
        }
        let id = win32_api::hwnd_to_u64(hwnd);
        if before.contains(&id) {
            return true;
        }
        let cls = win32_api::get_class_name(hwnd);
        if !is_relocatable_popup_class(&cls) {
            return true;
        }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut r) }.is_err() {
            return true;
        }
        let w = r.right - r.left;
        let h = r.bottom - r.top;
        // Skip 1x1 shell host placeholders and full-monitor overlays (Start Menu / Text Input).
        if w < 40 || h < 40 {
            return true;
        }
        let is_core = cls == "Windows.UI.Core.CoreWindow";
        if is_core && w >= target_w - 40 && h >= target_h - 40 {
            return true;
        }
        let cx = (r.left + r.right) / 2;
        let cy = (r.top + r.bottom) / 2;
        let inside_target = cx >= target_work.left
            && cx <= target_work.right
            && cy >= target_work.top
            && cy <= target_work.bottom + 96;
        // CoreWindow flyouts hug the right edge like native; menus, overflow and the language
        // switcher center on the clicked slot right above the mirror.
        found = Some((hwnd, cls, r, is_core, inside_target));
        false
    });
    found
}

/// Watches at 1ms cadence for a newly spawned system flyout/menu, relocates it onto the clicked
/// secondary monitor if it spawned on Monitor 1, and publishes `(hwnd, class)` immediately to
/// `shared.active_popup` so rapid follow-up toggle clicks see it without waiting for hold-time.
#[allow(clippy::too_many_arguments)]
fn relocate_spawned_popup(
    shared: &Arc<SharedMirrorState>,
    slot_key: &SlotKey,
    before: HashSet<u64>,
    target_work: RECT,
    dst_rect: RECT,
    click_x: i32,
    known_overflow: Option<HWND>,
) -> Option<(u64, String)> {
    let start = Instant::now();
    let deadline = start + Duration::from_millis(650);
    let mut tracked: Option<(HWND, String, bool)> = None;
    let mut hold_until: Option<Instant> = None;

    while Instant::now() < deadline {
        if let Some((hwnd, _, align_right)) = tracked.as_ref() {
            if !is_popup_still_visible(*hwnd) {
                break;
            }
            if let Some(r) = win32_api::get_window_rect(*hwnd) {
                let cx = (r.left + r.right) / 2;
                if cx < target_work.left || cx > target_work.right {
                    move_popup_to_target(*hwnd, r, target_work, dst_rect, click_x, *align_right);
                }
            }
            if hold_until.is_some_and(|t| Instant::now() >= t) {
                break;
            }
        } else {
            if let Some(ov) = known_overflow
                && is_popup_still_visible(ov)
                && let Some(r) = win32_api::get_window_rect(ov)
                && (r.right - r.left) >= 40
            {
                move_popup_to_target(ov, r, target_work, dst_rect, click_x, false);
                let cls = "NotifyIconOverflowWindow".to_string();
                if let Ok(mut g) = shared.active_popup.lock() {
                    *g = Some(ActivePopup {
                        slot: slot_key.clone(),
                        popup_hwnd: win32_api::hwnd_to_u64(ov),
                        popup_cls: cls.clone(),
                    });
                }
                tracked = Some((ov, cls, false));
                hold_until = Some(Instant::now() + Duration::from_millis(240));
                continue;
            }
            if let Some((hwnd, cls, r, align_right, inside_target)) =
                find_new_popup(&before, target_work)
            {
                if !inside_target {
                    move_popup_to_target(hwnd, r, target_work, dst_rect, click_x, align_right);
                }
                if let Ok(mut g) = shared.active_popup.lock() {
                    *g = Some(ActivePopup {
                        slot: slot_key.clone(),
                        popup_hwnd: win32_api::hwnd_to_u64(hwnd),
                        popup_cls: cls.clone(),
                    });
                }
                tracked = Some((hwnd, cls, align_right));
                let hold_ms = if inside_target { 80 } else { 240 };
                hold_until = Some(Instant::now() + Duration::from_millis(hold_ms));
                continue;
            }
        }
        let sleep_ms = if start.elapsed() < Duration::from_millis(140) {
            1
        } else {
            5
        };
        thread::sleep(Duration::from_millis(sleep_ms));
    }
    tracked.map(|(h, cls, _)| (win32_api::hwnd_to_u64(h), cls))
}

fn move_popup_to_target(
    hwnd: HWND,
    r: RECT,
    work: RECT,
    dst_rect: RECT,
    click_x: i32,
    align_right_edge: bool,
) {
    let w = (r.right - r.left).max(1);
    let h = (r.bottom - r.top).max(1);
    let max_x = (work.right - w).max(work.left);
    let new_x = if align_right_edge {
        max_x
    } else {
        (click_x - w / 2).clamp(work.left, max_x)
    };
    let max_y = (work.bottom - h).max(work.top);
    let new_y = (dst_rect.top - h).clamp(work.top, max_y);
    // SAFETY: Moves only newly-spawned flyout/menu window to the clicked secondary monitor.
    unsafe {
        let _ = SetWindowPos(
            hwnd,
            None,
            new_x,
            new_y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn forward_click(
    shared: Arc<SharedMirrorState>,
    mirror_hwnd: HWND,
    cmd_hwnd: HWND,
    tray_id: u64,
    src_notify_raw: u64,
    src_rect: RECT,
    dst_rect: RECT,
    lx: i32,
    ly: i32,
    kind: ClickKind,
    mouse_down_popups: Vec<(u64, String)>,
    mouse_down_active: Option<ActivePopup>,
) {
    let src_w = (src_rect.right - src_rect.left).max(1);
    let src_h = (src_rect.bottom - src_rect.top).max(1);
    let dst_w = (dst_rect.right - dst_rect.left).max(1);
    let dst_h = (dst_rect.bottom - dst_rect.top).max(1);

    let off_x = (dst_w - src_w).max(0);
    let off_y = (dst_h - src_h).max(0) / 2;
    let src_x = src_rect.left + (lx - off_x).clamp(0, src_w - 1);
    let src_y = src_rect.top + (ly - off_y).clamp(0, src_h - 1);
    let click_x = dst_rect.left + lx;
    let click_y = dst_rect.top + ly;
    let target_work = monitor_work_area(click_x, click_y);
    let cmd_raw = cmd_hwnd.0 as isize;
    let mirror_raw = mirror_hwnd.0 as isize;
    // SAFETY: Grant foreground permission right on click arrival.
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }

    thread::spawn(move || {
        let notify = HWND(src_notify_raw as usize as *mut c_void);
        let sec_tray = HWND(tray_id as usize as *mut c_void);
        let mirror = HWND(mirror_raw as *mut c_void);
        if !win32_api::is_valid_window(notify) {
            return;
        }

        let Some((child, child_rect, cls)) = find_child_at(notify, src_x, src_y) else {
            return;
        };
        let cx = (src_x - child_rect.left).max(0);
        let cy = (src_y - child_rect.top).max(0);
        let child_lp = LPARAM(pack_i16_pair(cx, cy) as isize);

        let resolved_toolbar = if cls == "ToolbarWindow32" {
            find_toolbar_icon_at(child, cx, cy)
        } else {
            None
        };
        let slot_key = match cls.as_str() {
            "Button" => SlotKey::Chevron,
            "TrayClockWClass" => SlotKey::Clock,
            "InputIndicatorButton" | "TrayInputIndicatorWClass" => SlotKey::InputIndicator,
            "TrayShowDesktopButtonWClass" => SlotKey::ShowDesktop,
            "ToolbarWindow32" => match resolved_toolbar {
                Some(icon) => SlotKey::ToolbarIcon {
                    owner_hwnd: win32_api::hwnd_to_u64(icon.owner_hwnd),
                    uid: icon.uid,
                },
                None => SlotKey::Other { x_bucket: lx / 16 },
            },
            _ => SlotKey::Other { x_bucket: lx / 16 },
        };

        // Route primary left-clicks on secondary mirrored tray into our Liquid Flyouts unless Shift is held.
        let shift_held = unsafe {
            windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(
                i32::from(windows::Win32::UI::Input::KeyboardAndMouse::VK_SHIFT.0),
            ) < 0
        };
        if matches!(kind, ClickKind::Left) && !shift_held {
            let handled = match cls.as_str() {
                "Button" => crate::flyouts::try_open_from_mirror(
                    crate::flyouts::FlyoutKind::TrayOverflow,
                    click_x,
                    click_y,
                ),
                "TrayClockWClass" => crate::flyouts::try_open_from_mirror(
                    crate::flyouts::FlyoutKind::Clock,
                    click_x,
                    click_y,
                ),
                "InputIndicatorButton" | "TrayInputIndicatorWClass" => crate::flyouts::try_open_from_mirror(
                    crate::flyouts::FlyoutKind::Language,
                    click_x,
                    click_y,
                ),
                "ToolbarWindow32" => crate::flyouts::try_open_tray_icon_from_mirror(
                    src_x, src_y, click_x, click_y,
                ),
                _ => false,
            };
            if handled {
                return;
            }
            // Non-flyout mirror click dismisses any open Liquid Flyout on another monitor.
            crate::flyouts::close_active_flyout();
        } else if matches!(kind, ClickKind::Right) && !shift_held {
            let handled = match cls.as_str() {
                "TrayClockWClass" => {
                    crate::flyouts::try_open_context_menu_from_mirror("clock", src_x, src_y, click_x, click_y)
                }
                "TrayInputIndicatorWClass" => {
                    crate::flyouts::try_open_context_menu_from_mirror("language", src_x, src_y, click_x, click_y)
                }
                "Button" => {
                    crate::flyouts::try_open_context_menu_from_mirror("overflow_btn", src_x, src_y, click_x, click_y)
                }
                "ToolbarWindow32" => {
                    crate::flyouts::try_open_context_menu_from_mirror("tray_icon", src_x, src_y, click_x, click_y)
                }
                _ => false,
            };
            if handled {
                return;
            }
        }

        // Handle repeat-click toggle close & cross-dismiss before opening any new flyout/menu.
        if matches!(kind, ClickKind::Left | ClickKind::Right) {
            match decide_click_action(&slot_key, &mouse_down_popups, mouse_down_active.as_ref()) {
                ClickDecision::CloseOnly(to_close) if kind == ClickKind::Left => {
                    dismiss_popups_and_wait(&to_close, notify, sec_tray, mirror, false);
                    if let Ok(mut g) = shared.active_popup.lock() {
                        *g = None;
                    }
                    return;
                }
                ClickDecision::CloseOnly(to_close) | ClickDecision::DismissThenOpen(to_close) => {
                    dismiss_popups_and_wait(&to_close, notify, sec_tray, mirror, true);
                    if let Ok(mut g) = shared.active_popup.lock() {
                        *g = None;
                    }
                }
                ClickDecision::OpenOnly => {}
            }
        }

        let before = snapshot_visible_popups();
        let mut spawned: Option<(u64, String)> = None;

        match cls.as_str() {
            "Button" => {
                if matches!(kind, ClickKind::Left | ClickKind::LeftDouble) {
                    let overflow = unsafe {
                        FindWindowW(windows::core::w!("NotifyIconOverflowWindow"), PCWSTR::null())
                            .ok()
                            .filter(|h| !h.is_invalid())
                    };
                    // SAFETY: Opens Explorer's overflow tray popup (`^`) without moving cursor.
                    unsafe {
                        let _ = PostMessageW(Some(child), BM_CLICK, WPARAM(0), LPARAM(0));
                    }
                    spawned = relocate_spawned_popup(
                        &shared,
                        &slot_key,
                        before,
                        target_work,
                        dst_rect,
                        click_x,
                        overflow,
                    );
                }
            }
            "ToolbarWindow32" => {
                if let Some(icon) = resolved_toolbar {
                    let owner_cls = win32_api::get_class_name(icon.owner_hwnd);
                    let is_v4_left = icon.version >= 4 && matches!(kind, ClickKind::Left);
                    if is_v4_left {
                        if !invoke_uia_button_at(notify, src_x, src_y) {
                            dispatch_tray_icon_callback(icon, click_x, click_y, kind);
                        }
                        spawned = relocate_spawned_popup(
                            &shared,
                            &slot_key,
                            before,
                            target_work,
                            dst_rect,
                            click_x,
                            None,
                        );
                    } else if owner_cls == "TrayiconMessageWindow"
                        && matches!(kind, ClickKind::Left)
                    {
                        dispatch_tray_icon_callback(icon, click_x, click_y, ClickKind::LeftDouble);
                    } else {
                        dispatch_tray_icon_callback(icon, click_x, click_y, kind);
                        if matches!(kind, ClickKind::Right | ClickKind::Left) {
                            spawned = relocate_spawned_popup(
                                &shared,
                                &slot_key,
                                before,
                                target_work,
                                dst_rect,
                                click_x,
                                None,
                            );
                        }
                    }
                } else if matches!(kind, ClickKind::Left) {
                    let _ = invoke_uia_button_at(notify, src_x, src_y);
                    spawned = relocate_spawned_popup(
                        &shared,
                        &slot_key,
                        before,
                        target_work,
                        dst_rect,
                        click_x,
                        None,
                    );
                }
            }
            "TrayClockWClass" => match kind {
                ClickKind::Left | ClickKind::LeftDouble => {
                    // MSAA `accDoDefaultAction` on the secondary taskbar's hidden `ClockButton`
                    // opens the Clock/Calendar flyout directly on the secondary monitor even when
                    // `ClockButton` is hidden (0-width) and toggles cleanly without WM_CLOSE.
                    let sec_clock = win32_api::find_child_by_class(sec_tray, "ClockButton");
                    let invoked = sec_clock.is_some_and(invoke_msaa_default)
                        || invoke_msaa_default(child);
                    if !invoked {
                        let target_clock = sec_clock.unwrap_or(child);
                        let lp = if sec_clock.is_some() {
                            LPARAM(pack_i16_pair(16, 16) as isize)
                        } else {
                            child_lp
                        };
                        // SAFETY: Fallback direct click messages to Clock control.
                        unsafe {
                            let _ = PostMessageW(Some(target_clock), WM_MOUSEMOVE, WPARAM(0), lp);
                            let _ = PostMessageW(
                                Some(target_clock),
                                WM_LBUTTONDOWN,
                                WPARAM(MK_LBUTTON_WP),
                                lp,
                            );
                            thread::sleep(Duration::from_millis(12));
                            let _ = PostMessageW(Some(target_clock), WM_LBUTTONUP, WPARAM(0), lp);
                        }
                    }
                    spawned = relocate_spawned_popup(
                        &shared,
                        &slot_key,
                        before,
                        target_work,
                        dst_rect,
                        click_x,
                        None,
                    );
                }
                ClickKind::Right => {
                    // SAFETY: Posts right-click + context menu to primary clock control.
                    unsafe {
                        let _ = PostMessageW(
                            Some(child),
                            WM_RBUTTONDOWN,
                            WPARAM(MK_RBUTTON_WP),
                            child_lp,
                        );
                        thread::sleep(Duration::from_millis(12));
                        let _ = PostMessageW(Some(child), WM_RBUTTONUP, WPARAM(0), child_lp);
                        let _ = PostMessageW(
                            Some(child),
                            WM_CONTEXTMENU,
                            WPARAM(child.0 as usize),
                            LPARAM(pack_i16_pair(click_x, click_y) as isize),
                        );
                    }
                    spawned = relocate_spawned_popup(
                        &shared,
                        &slot_key,
                        before,
                        target_work,
                        dst_rect,
                        click_x,
                        None,
                    );
                }
                ClickKind::Middle => {}
            },
            "InputIndicatorButton" | "TrayInputIndicatorWClass" => {
                if matches!(kind, ClickKind::Left | ClickKind::LeftDouble) {
                    // Opens the native Windows 10 language switcher flyout (`Shell_InputSwitchTopLevelWindow`)
                    // instead of immediately cycling layout, matching primary taskbar behavior 1-to-1.
                    let input_btn = find_input_indicator_button(notify).unwrap_or(child);
                    if !invoke_msaa_default(input_btn) && !invoke_uia_button_at(notify, src_x, src_y)
                    {
                        // SAFETY: Fallback direct click on InputIndicatorButton.
                        unsafe {
                            let _ = PostMessageW(
                                Some(child),
                                WM_LBUTTONDOWN,
                                WPARAM(MK_LBUTTON_WP),
                                child_lp,
                            );
                            thread::sleep(Duration::from_millis(12));
                            let _ = PostMessageW(Some(child), WM_LBUTTONUP, WPARAM(0), child_lp);
                        }
                    }
                    spawned = relocate_spawned_popup(
                        &shared,
                        &slot_key,
                        before,
                        target_work,
                        dst_rect,
                        click_x,
                        None,
                    );
                }
            }
            "TrayShowDesktopButtonWClass" => {
                if matches!(kind, ClickKind::Left | ClickKind::LeftDouble)
                    && !invoke_uia_button_at(notify, src_x, src_y)
                {
                    // SAFETY: Fallback direct click on Show Desktop strip.
                    unsafe {
                        let _ = PostMessageW(
                            Some(child),
                            WM_LBUTTONDOWN,
                            WPARAM(MK_LBUTTON_WP),
                            child_lp,
                        );
                        thread::sleep(Duration::from_millis(12));
                        let _ = PostMessageW(Some(child), WM_LBUTTONUP, WPARAM(0), child_lp);
                    }
                }
            }
            _ => {
                if matches!(kind, ClickKind::Left) {
                    let _ = invoke_uia_button_at(notify, src_x, src_y);
                    spawned = relocate_spawned_popup(
                        &shared,
                        &slot_key,
                        before,
                        target_work,
                        dst_rect,
                        click_x,
                        None,
                    );
                }
            }
        }

        if let Some((popup_hwnd, _)) = spawned.as_ref() {
            // SAFETY: Valid hidden command window handle (if thread stopped, PostMessageW safely fails).
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(cmd_raw as *mut _)),
                    WM_ARM_POPUP_WATCH,
                    WPARAM(*popup_hwnd as usize),
                    LPARAM(0),
                );
            }
        }
        if let Ok(mut g) = shared.active_popup.lock() {
            *g = spawned.map(|(popup_hwnd, popup_cls)| ActivePopup {
                slot: slot_key,
                popup_hwnd,
                popup_cls,
            });
        }

        for delay in [80u64, 240] {
            thread::sleep(Duration::from_millis(delay));
            // SAFETY: Valid hidden command window handle (if thread stopped, PostMessageW safely fails).
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(cmd_raw as *mut _)),
                    WM_FORCE_REDRAW,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    });
}

fn register_classes() {
    REGISTER_ONCE.call_once(|| {
        // SAFETY: Registers mirror and command window classes once per process.
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
            let wc_mirror = WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(mirror_wnd_proc),
                hInstance: hinst.into(),
                hCursor: cursor,
                lpszClassName: MIRROR_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc_mirror);

            let wc_cmd = WNDCLASSW {
                lpfnWndProc: Some(cmd_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: CMD_CLASS,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc_cmd);
        }
    });
}

unsafe extern "system" fn cmd_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn map_src_rect_to_dst_screen(child: RECT, src_rect: RECT, dst_rect: RECT) -> RECT {
    let src_w = (src_rect.right - src_rect.left).max(1);
    let src_h = (src_rect.bottom - src_rect.top).max(1);
    let dst_w = (dst_rect.right - dst_rect.left).max(1);
    let dst_h = (dst_rect.bottom - dst_rect.top).max(1);
    let off_x = (dst_w - src_w).max(0);
    let off_y = (dst_h - src_h).max(0) / 2;
    RECT {
        left: dst_rect.left + off_x + (child.left - src_rect.left),
        top: dst_rect.top + off_y + (child.top - src_rect.top),
        right: dst_rect.left + off_x + (child.right - src_rect.left),
        bottom: dst_rect.top + off_y + (child.bottom - src_rect.top),
    }
}

fn slot_at(slots: &[RECT], lx: i32, ly: i32) -> Option<RECT> {
    slots
        .iter()
        .copied()
        .find(|r| lx >= r.left && lx < r.right && ly >= r.top && ly < r.bottom)
}

unsafe extern "system" fn mirror_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => {
            let mouse_msg = ((lparam.0 >> 16) & 0xFFFF) as u32;
            if matches!(mouse_msg, WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN) {
                let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowClickCtx;
                if !ptr.is_null() {
                    let ctx = unsafe { &mut *ptr };
                    capture_mouse_down_state(ctx);
                    let pos = unsafe { GetMessagePos() };
                    let mx = (pos & 0xFFFF) as i16 as i32;
                    let my = ((pos >> 16) & 0xFFFF) as i16 as i32;
                    let on_clock = mouse_msg == WM_LBUTTONDOWN
                        && ctx.clock_screen_rect.is_some_and(|r| {
                            mx >= r.left && mx < r.right && my >= r.top && my < r.bottom
                        });
                    if !ctx.mouse_down_popups.is_empty() || on_clock {
                        // Activate when a flyout is open (native CoreWindow deactivation without
                        // WM_CLOSE) or on Clock click (grants foreground right for Clock flyout).
                        return LRESULT(MA_ACTIVATE as isize);
                    }
                }
            }
            LRESULT(MA_NOACTIVATE as isize)
        }
        WM_SETCURSOR => {
            // SAFETY: Standard arrow cursor on hover.
            unsafe {
                if let Ok(cur) = LoadCursorW(None, IDC_ARROW) {
                    let _ = SetCursor(Some(cur));
                }
            }
            LRESULT(1)
        }
        WM_MOUSEMOVE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowClickCtx;
            if !ptr.is_null() {
                let ctx = unsafe { &mut *ptr };
                if !ctx.tracking_leave {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    if unsafe { TrackMouseEvent(&mut tme) }.is_ok() {
                        ctx.tracking_leave = true;
                    }
                }
                let lx = (lparam.0 & 0xFFFF) as i16 as i32;
                let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let next = slot_at(&ctx.slots, lx, ly);
                if next != ctx.hover_rect {
                    ctx.hover_rect = next;
                    unsafe {
                        let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_HOVER_REDRAW, WPARAM(0), LPARAM(0));
                    }
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowClickCtx;
            if !ptr.is_null() {
                let ctx = unsafe { &mut *ptr };
                ctx.tracking_leave = false;
                if ctx.hover_rect.is_some() || ctx.pressed {
                    ctx.hover_rect = None;
                    ctx.pressed = false;
                    ctx.mouse_down_captured_at = None;
                    unsafe {
                        let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_HOVER_REDRAW, WPARAM(0), LPARAM(0));
                    }
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowClickCtx;
            if !ptr.is_null() {
                let ctx = unsafe { &mut *ptr };
                let lx = (lparam.0 & 0xFFFF) as i16 as i32;
                let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                ctx.hover_rect = slot_at(&ctx.slots, lx, ly);
                ctx.pressed = true;
                ctx.drag_start_local = (msg == WM_LBUTTONDOWN).then_some((lx, ly));
                // Keep snapshot taken in `WM_MOUSEACTIVATE` (before win32k deactivation dismissed
                // the flyout); snapshot here for synthetic PostMessage clicks or stale captures.
                let fresh = ctx
                    .mouse_down_captured_at
                    .is_some_and(|t| t.elapsed() < Duration::from_millis(250));
                if !fresh {
                    capture_mouse_down_state(ctx);
                }
                unsafe {
                    let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_HOVER_REDRAW, WPARAM(0), LPARAM(0));
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP | WM_LBUTTONDBLCLK => {
            // SAFETY: Reads `WindowClickCtx` attached in `create_mirror_window`.
            let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut WindowClickCtx;
            if !ptr.is_null() {
                let ctx = unsafe { &mut *ptr };
                let lx = (lparam.0 & 0xFFFF) as i16 as i32;
                let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                if ctx.pressed {
                    ctx.pressed = false;
                    unsafe {
                        let _ = PostMessageW(Some(ctx.cmd_hwnd), WM_HOVER_REDRAW, WPARAM(0), LPARAM(0));
                    }
                }
                let kind = match msg {
                    WM_RBUTTONUP => ClickKind::Right,
                    WM_MBUTTONUP => ClickKind::Middle,
                    WM_LBUTTONDBLCLK => ClickKind::LeftDouble,
                    _ => ClickKind::Left,
                };
                ctx.mouse_down_captured_at = None;
                let down_popups = std::mem::take(&mut ctx.mouse_down_popups);
                let down_active = ctx.mouse_down_active.take();
                let drag_start = ctx.drag_start_local.take();
                // Support drag-and-drop on secondary tray mirror: dragging a visible tray icon onto `^` hides it in overflow.
                if msg == WM_LBUTTONUP
                    && let Some((sx0, sy0)) = drag_start
                    && ((lx - sx0).abs() > 10 || (ly - sy0).abs() > 10)
                    && try_handle_mirror_drag_to_overflow(ctx.src_notify_hwnd, ctx.src_rect, ctx.dst_rect, sx0, sy0, lx, ly)
                {
                    return LRESULT(0);
                }
                forward_click(
                    Arc::clone(&ctx.shared),
                    hwnd,
                    ctx.cmd_hwnd,
                    ctx.tray_id,
                    ctx.src_notify_hwnd,
                    ctx.src_rect,
                    ctx.dst_rect,
                    lx,
                    ly,
                    kind,
                    down_popups,
                    down_active,
                );
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn try_handle_mirror_drag_to_overflow(
    src_notify_raw: u64,
    src_rect: RECT,
    dst_rect: RECT,
    start_lx: i32,
    start_ly: i32,
    end_lx: i32,
    end_ly: i32,
) -> bool {
    let notify = HWND(src_notify_raw as usize as *mut c_void);
    if !win32_api::is_valid_window(notify) {
        return false;
    }
    let src_w = (src_rect.right - src_rect.left).max(1);
    let src_h = (src_rect.bottom - src_rect.top).max(1);
    let dst_w = (dst_rect.right - dst_rect.left).max(1);
    let dst_h = (dst_rect.bottom - dst_rect.top).max(1);
    let off_x = (dst_w - src_w).max(0);
    let off_y = (dst_h - src_h).max(0) / 2;

    let src_x0 = src_rect.left + (start_lx - off_x).clamp(0, src_w - 1);
    let src_y0 = src_rect.top + (start_ly - off_y).clamp(0, src_h - 1);
    let src_x1 = src_rect.left + (end_lx - off_x).clamp(0, src_w - 1);
    let src_y1 = src_rect.top + (end_ly - off_y).clamp(0, src_h - 1);

    let Some((_, _, end_cls)) = find_child_at(notify, src_x1, src_y1) else {
        return false;
    };
    if end_cls != "Button" {
        return false;
    }
    let Some(icon) = crate::flyouts::tray_overflow::read_visible_tray_icon_at(src_x0, src_y0) else {
        return false;
    };
    // Do not hide system Volume/Network icons when dragging accidentally.
    if crate::flyouts::classify_tray_tooltip(&icon.tooltip).is_some() {
        return false;
    }
    if icon.owner_hwnd.is_invalid() {
        return false;
    }
    crate::flyouts::tray_overflow::set_tray_icon_promoted_async(
        icon.owner_hwnd,
        icon.uid,
        icon.exe_path,
        false,
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_at_hits_matching_tile_and_misses_gaps() {
        let slots = vec![
            RECT { left: 0, top: 0, right: 24, bottom: 40 },
            RECT { left: 24, top: 0, right: 48, bottom: 40 },
            RECT { left: 100, top: 0, right: 166, bottom: 40 },
        ];
        assert_eq!(slot_at(&slots, 12, 20), Some(slots[0]));
        assert_eq!(slot_at(&slots, 24, 0), Some(slots[1]));
        assert_eq!(slot_at(&slots, 70, 20), None);
        assert_eq!(slot_at(&slots, 165, 39), Some(slots[2]));
        assert_eq!(slot_at(&slots, 166, 20), None);
    }

    #[test]
    fn detect_light_highlight_adapts_to_dark_and_light_taskbar_icons() {
        // White text/icons on dark taskbar -> use light hover highlight.
        let white_icons: Vec<u8> = [255u8, 255, 255, 255].repeat(32);
        assert!(detect_light_highlight(&white_icons));
        // Dark text/icons on light taskbar -> use dark hover highlight.
        let dark_icons: Vec<u8> = [20u8, 20, 20, 255].repeat(32);
        assert!(!detect_light_highlight(&dark_icons));
    }

    #[test]
    fn decide_click_action_toggles_same_slot_and_cross_dismisses_other_slot() {
        let vol_slot = SlotKey::ToolbarIcon {
            owner_hwnd: 100,
            uid: 1,
        };
        let clock_slot = SlotKey::Clock;
        let open_clock = vec![(500u64, "Windows.UI.Core.CoreWindow".to_string())];
        let active_clock = ActivePopup {
            slot: clock_slot.clone(),
            popup_hwnd: 500,
            popup_cls: "Windows.UI.Core.CoreWindow".to_string(),
        };

        // No popup open -> OpenOnly.
        assert_eq!(decide_click_action(&clock_slot, &[], None), ClickDecision::OpenOnly);
        // Repeat-click same slot (Clock -> Clock) -> CloseOnly (no reopen!).
        assert_eq!(
            decide_click_action(&clock_slot, &open_clock, Some(&active_clock)),
            ClickDecision::CloseOnly(open_clock.clone())
        );
        // Cross-click different slot (Clock open -> click Volume) -> DismissThenOpen.
        assert_eq!(
            decide_click_action(&vol_slot, &open_clock, Some(&active_clock)),
            ClickDecision::DismissThenOpen(open_clock)
        );
        // Overflow & InputIndicator toggle closed even if opened from Monitor 1 (no tracked state).
        let open_input = vec![(777u64, "Shell_InputSwitchTopLevelWindow".to_string())];
        assert_eq!(
            decide_click_action(&SlotKey::InputIndicator, &open_input, None),
            ClickDecision::CloseOnly(open_input)
        );
    }

    #[test]
    fn popup_light_dismissed_by_the_same_pointer_down_toggles_closed() {
        let core = "Windows.UI.Core.CoreWindow".to_string();
        let active_clock = ActivePopup {
            slot: SlotKey::Clock,
            popup_hwnd: 500,
            popup_cls: core.clone(),
        };

        // Clock hid 20ms before our snapshot: same-slot click must close, not reopen.
        let mut popups = Vec::new();
        include_recently_dismissed(&mut popups, Some(&active_clock), Some((500, Duration::from_millis(20))));
        assert_eq!(popups, vec![(500u64, core.clone())]);
        assert_eq!(
            decide_click_action(&SlotKey::Clock, &popups, Some(&active_clock)),
            ClickDecision::CloseOnly(popups.clone())
        );
        // ...while another slot still opens its own popup after the (no-op) dismiss.
        assert_eq!(
            decide_click_action(&SlotKey::InputIndicator, &popups, Some(&active_clock)),
            ClickDecision::DismissThenOpen(popups.clone())
        );

        // Hidden long ago (user dismissed it elsewhere) -> a fresh click reopens.
        let mut stale = Vec::new();
        include_recently_dismissed(&mut stale, Some(&active_clock), Some((500, Duration::from_millis(900))));
        assert!(stale.is_empty());
        assert_eq!(decide_click_action(&SlotKey::Clock, &stale, Some(&active_clock)), ClickDecision::OpenOnly);

        // A different HWND hiding, or nothing tracked, never fakes an open popup.
        let mut other = Vec::new();
        include_recently_dismissed(&mut other, Some(&active_clock), Some((501, Duration::from_millis(10))));
        include_recently_dismissed(&mut other, None, Some((500, Duration::from_millis(10))));
        assert!(other.is_empty());

        // Still visible in the snapshot -> not duplicated.
        let mut visible = vec![(500u64, core.clone())];
        include_recently_dismissed(&mut visible, Some(&active_clock), Some((500, Duration::from_millis(5))));
        assert_eq!(visible.len(), 1);
    }

    #[test]
    fn visible_cadence_bursts_after_events_then_idles_at_2s() {
        let now = Instant::now();
        assert_eq!(visible_cadence_ms(now, now + FAST_BURST_WINDOW), TIMER_FAST_MS);
        assert_eq!(visible_cadence_ms(now + FAST_BURST_WINDOW, now + FAST_BURST_WINDOW), TIMER_IDLE_MS);
        assert_eq!(TIMER_IDLE_MS, 2000);
        assert!(IDLE_REDRAW_AFTER < Duration::from_millis(u64::from(TIMER_IDLE_MS)));
        assert!(CROSS_DISMISS_WAIT <= Duration::from_millis(80));
    }

    #[test]
    fn map_src_rect_to_dst_screen_aligns_right_and_centers_vertically() {
        let src = RECT { left: 1669, top: 1040, right: 1920, bottom: 1080 };
        let dst = RECT { left: 3589, top: 1040, right: 3840, bottom: 1080 };
        let clk = RECT { left: 1849, top: 1040, right: 1915, bottom: 1080 };
        let mapped = map_src_rect_to_dst_screen(clk, src, dst);
        assert_eq!(
            (mapped.left, mapped.top, mapped.right, mapped.bottom),
            (3769, 1040, 3835, 1080)
        );
    }

    #[test]
    fn occlusion_helpers_match_fullscreen_and_ignore_shell_popups() {
        let tray = RECT { left: 3613, top: 1040, right: 3840, bottom: 1080 };
        let fullscreen_d2 = RECT { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let maximized_d2 = RECT { left: 1920, top: 0, right: 3840, bottom: 1040 };
        let fullscreen_d1 = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        assert!(rect_covers(fullscreen_d2, tray));
        assert!(!rect_covers(maximized_d2, tray));
        assert!(!rect_covers(fullscreen_d1, tray));

        assert!(is_ignored_occluder_class("Shell_SecondaryTrayWnd"));
        assert!(is_ignored_occluder_class("Windows.UI.Core.CoreWindow"));
        assert!(is_ignored_occluder_class("NotifyIconOverflowWindow"));
        assert!(is_ignored_occluder_class("TaskbarFlow_TrayMirror"));
        assert!(!is_ignored_occluder_class("Chrome_WidgetWin_1"));
        assert!(!is_ignored_occluder_class("UnrealWindow"));
    }
}
